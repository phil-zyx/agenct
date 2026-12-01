// Tasks, nodes, roles, crons, dispatch rules, and audit tab for the Muse Drawer.
import { api, esc, fmtTime, showToast } from './api.js';
import { playTap } from './sound.js';
import { cleanPreviewLine, describeTask, renderStepTrailHtml, stripNoise } from './triage.js';
import { COPY_BTN_HTML, bindHoldAction, openContextMenu } from './ui.js';
import {
  ROLE_PRESETS,
  TARGET_LABEL,
  TASK_STATUS_LABEL,
  bindNodeHandlers,
  compactTextHtml,
  formatStage,
  nodesCardHtml,
  parseCapabilities,
  rolesCardHtml,
} from './drawer-helpers.js';

export function createTasksTab({
  state,
  ctx,
  bodyEl,
  onRefresh,
  onPromptChat,
  onFilterThread,
  onClearThread,
}) {
  const taskTimers = new Map();
  let elapsedTimer = null;

  function stopTaskElapsed() {
    if (elapsedTimer === null) return;
    clearInterval(elapsedTimer);
    elapsedTimer = null;
  }

  function updateTaskElapsed() {
    const now = performance.now();
    for (const el of bodyEl.querySelectorAll('[data-triage-elapsed]')) {
      const { elapsed, since } = taskTimers.get(el.dataset.triageElapsed);
      const seconds = Math.floor((elapsed ?? 0) + (now - since) / 1000);
      el.textContent = `${elapsed === null ? '已观察' : '已用时'} ${seconds} 秒`;
    }
  }

  function renderTasksTab() {
    const roles = state.roles || [];
    const threads = state.threads || [];
    const tasks = state.tasks || [];
    const goals = state.goals || [];
    const crons = state.crons || [];
    const nodes = state.nodes || [];
    const elevatedNodeIds = new Set(nodes.filter((n) => parseCapabilities(n.capabilities).elevated).map((n) => n.id));
    const anyElevatedNode = elevatedNodeIds.size > 0;
    const uid = state.user?.id;
    const taskViews = new Map(tasks.map((task) => [task, describeTask(task)]));
    const openLogs = new Set(
      Array.from(bodyEl.querySelectorAll('[data-triage-log][open]'), (el) => el.dataset.triageLog),
    );
    const openFolds = new Set(
      Array.from(bodyEl.querySelectorAll('[data-drawer-fold][open]'), (el) => el.dataset.drawerFold),
    );
    const runningIds = new Set();

    function renderTaskProgress(task) {
      const view = taskViews.get(task)?.progress;
      if (!view) return '';
      const isRunning = task.status === 'running';
      const stage = formatStage(view.stage) || (isRunning
        ? (task.job_status === 'queued' ? '等待节点接单' : '执行中')
        : '');
      if (isRunning) {
        const timer = taskTimers.get(task.id);
        if (!timer || timer.revision !== task.revision || timer.jobStatus !== task.job_status || timer.elapsed !== view.elapsed) {
          taskTimers.set(task.id, {
            revision: task.revision, jobStatus: task.job_status, elapsed: view.elapsed, since: performance.now(),
          });
        }
        runningIds.add(task.id);
      }
      const elapsed = isRunning ? `<span data-triage-elapsed="${esc(task.id)}"></span>`
        : view.elapsed === null ? '' : `已用时 ${Math.floor(view.elapsed)} 秒`;
      const progress = [
        stage ? esc(stage) : '',
        elapsed,
      ].filter(Boolean).join(' · ');
      const logKey = `${task.id}:${task.revision ?? ''}`;
      const formattedLines = view.logTail
        ? (view.logTail.includes('\n') ? view.logTail.split(/\r?\n/) : view.logTail.split(/\s+\|\s+/))
            .map((s) => s.trim())
            .filter(Boolean)
            .filter((s, idx, arr) => idx === 0 || s !== arr[idx - 1])
        : [];
      const log = formattedLines.length
        ? `<details class="node-repos" data-triage-log="${esc(logKey)}"${openLogs.has(logKey) ? ' open' : ''}><summary>执行动态 (${formattedLines.length})</summary><div class="item-sub detail-body step-trail-box">${renderStepTrailHtml(formattedLines)}</div></details>`
        : '';
      const links = view.links.map((url) => `<div class="item-sub"><a href="${esc(url)}" target="_blank" rel="noopener noreferrer">${esc(url)}</a></div>`).join('');
      return `${progress ? `<div class="item-sub">${progress}</div>` : ''}${log}${links}`;
    }

    // Group tasks by implicit thread_id; outbound delegations go to their own neutral fold.
    const tasksByThread = new Map();
    const goalByThread = new Map();
    for (const g of goals) {
      if (g.thread_id && !goalByThread.has(g.thread_id)) {
        goalByThread.set(g.thread_id, g);
      }
    }
    const GOAL_STATUS_META = {
      active: { label: '自主推进中', cls: 'warn' },
      waiting: { label: '等待中', cls: 'warn' },
      blocked: { label: '受阻熔断', cls: 'danger' },
      done: { label: '已完成', cls: 'ok' },
      canceled: { label: '已取消', cls: '' },
    };
    const FACT_ICON = {
      receipt: '✓',
      evidence: '◈',
      work_order: '▶',
      review: '◎',
      human: '★',
      note: '·',
    };
    const isActiveGoal = (g) => !!g && (g.status === 'active' || g.status === 'waiting' || g.status === 'blocked');

    function renderGoalBox(g) {
      if (!g) return '';
      const stMeta = GOAL_STATUS_META[g.status] || { label: g.status, cls: '' };
      const metaChips = [
        `<span class="goal-chip">Tier ${esc(String(g.risk_tier ?? 1))}</span>`,
        `<span class="goal-chip">轮次 ${esc(String(g.iterations_used || 0))}/${esc(String(g.max_iterations || 0))}</span>`,
        `<span class="goal-chip">工单 ${esc(String(g.work_orders_used || 0))}/${esc(String(g.max_work_orders || 0))}</span>`,
      ];
      if (g.project_name) {
        metaChips.push(`<span class="goal-chip">${esc(g.project_name)}</span>`);
      }
      if (g.artifact_branch) {
        metaChips.push(`<span class="goal-chip is-branch">${esc(g.artifact_branch)}</span>`);
      }
      const recentFacts = (g.facts || []).slice(-4);
      const factsHtml = recentFacts
        .map((f) => {
          const ic = FACT_ICON[f.kind] || '·';
          let extra = '';
          if (f.kind === 'receipt' && f.payload && typeof f.payload === 'object') {
            const gates = Array.isArray(f.payload.gates) ? f.payload.gates : [];
            if (gates.length) {
              const passCnt = gates.filter((x) => x.status === 'pass').length;
              const failCnt = gates.filter((x) => x.status === 'fail').length;
              extra = failCnt > 0
                ? `<span class="goal-fact-meta fail">门禁 ${failCnt} 失败</span>`
                : `<span class="goal-fact-meta ok">门禁 ${passCnt}/${gates.length}</span>`;
            } else if (f.payload.outcome === 'failed') {
              extra = '<span class="goal-fact-meta fail">失败</span>';
            }
          }
          return `
            <div class="goal-fact is-${esc(f.kind)}">
              <span class="goal-fact-ic" aria-hidden="true">${ic}</span>
              <span class="goal-fact-title">${esc(f.title)}</span>
              ${extra}
            </div>`;
        })
        .join('');
      const decision = g.pending_decision || null;
      const dKind = decision?.kind || '';
      const choiceOpts = Array.isArray(decision?.options) ? decision.options.filter(Boolean).slice(0, 4) : [];
      const choiceHtml = choiceOpts.length
        ? `<div class="deck-goal-choices">${choiceOpts.map((opt) => `<button type="button" class="sm primary deck-choice-btn" data-goal-id="${esc(g.id)}" data-goal-action="resume" data-goal-choice="${esc(opt)}">${esc(opt)}</button>`).join('')}</div>`
        : '';
      const btns = [];
      if (decision) {
        if (dKind === 'start') {
          btns.push(`<button type="button" class="sm primary" data-goal-id="${esc(g.id)}" data-goal-action="approve">开始执行</button>`);
          btns.push(`<button type="button" class="sm danger" data-goal-id="${esc(g.id)}" data-goal-action="cancel">取消目标</button>`);
        } else if (dKind === 'signoff') {
          btns.push(`<button type="button" class="sm primary" data-goal-id="${esc(g.id)}" data-goal-action="complete">确认验收完成</button>`);
          btns.push(`<button type="button" class="sm" data-goal-id="${esc(g.id)}" data-goal-action="resume">继续修改</button>`);
          btns.push(`<button type="button" class="sm danger" data-goal-id="${esc(g.id)}" data-goal-action="cancel">取消目标</button>`);
        } else if (dKind === 'decision') {
          if (!choiceOpts.length) {
            btns.push(`<button type="button" class="sm primary" data-goal-id="${esc(g.id)}" data-goal-action="resume">继续推进</button>`);
          }
          if ((g.facts || []).length > 0) {
            btns.push(`<button type="button" class="sm" data-goal-id="${esc(g.id)}" data-goal-action="complete">确认验收完成</button>`);
          }
          btns.push(`<button type="button" class="sm danger" data-goal-id="${esc(g.id)}" data-goal-action="cancel">取消目标</button>`);
        } else if (dKind === 'blocked') {
          btns.push(`<button type="button" class="sm primary" data-goal-id="${esc(g.id)}" data-goal-action="resume">已处理，恢复推进</button>`);
          btns.push(`<button type="button" class="sm danger" data-goal-id="${esc(g.id)}" data-goal-action="cancel">放弃目标</button>`);
        } else {
          btns.push(`<button type="button" class="sm primary" data-goal-id="${esc(g.id)}" data-goal-action="resume">继续推进</button>`);
          if ((g.facts || []).length > 0) {
            btns.push(`<button type="button" class="sm" data-goal-id="${esc(g.id)}" data-goal-action="complete">确认验收完成</button>`);
          }
          btns.push(`<button type="button" class="sm danger" data-goal-id="${esc(g.id)}" data-goal-action="cancel">取消目标</button>`);
        }
      } else if (g.status === 'active' || g.status === 'waiting') {
        btns.push(`<button type="button" class="sm" data-goal-id="${esc(g.id)}" data-goal-action="pause">暂停推进</button>`);
        btns.push(`<button type="button" class="sm danger" data-goal-id="${esc(g.id)}" data-goal-action="cancel">取消目标</button>`);
      }
      const noteText = decision?.prompt || (g.status === 'blocked' ? g.block_reason : (g.status === 'waiting' ? g.waiting_reason : ''));
      const ctxText = decision?.context || '';
      const noteHtml = noteText
        ? `<div class="sandbox-block-note">${esc(noteText)}</div>`
        : '';
      const ctxHtml = ctxText
        ? `<div class="deck-goal-context">${esc(ctxText)}</div>`
        : '';
      return `
        <div class="goal-box">
          <div class="goal-head">
            <span class="goal-progress-text">自主目标 · ${(g.facts || []).length} 条事实</span>
            <span class="badge ${esc(stMeta.cls)}">${esc(stMeta.label)}</span>
          </div>
          <div class="goal-meta-row">${metaChips.join('')}</div>
          ${noteHtml}
          ${ctxHtml}
          ${factsHtml ? `<div class="goal-facts">${factsHtml}</div>` : ''}
          ${choiceHtml}
          ${btns.length ? `<div class="row mt-6">${btns.join('')}</div>` : ''}
        </div>`;
    }

    const legacyGroups = new Map();
    const standaloneCollab = [];
    const outboundCollab = [];

    for (const t of tasks) {
      if (uid && t.owner_id !== uid) {
        outboundCollab.push(t);
      } else if (t.thread_id) {
        if (!tasksByThread.has(t.thread_id)) tasksByThread.set(t.thread_id, []);
        tasksByThread.get(t.thread_id).push(t);
      } else if (t.requester_id !== t.owner_id) {
        standaloneCollab.push(t);
      } else {
        const key = (t.title || t.id).trim();
        if (!legacyGroups.has(key)) legacyGroups.set(key, []);
        legacyGroups.get(key).push(t);
      }
    }

    function renderRunsDetails(runs) {
      if (!runs.length) return '';
      if (runs.length === 1) {
        const clean = stripNoise(runs[0].result);
        return clean
          ? `<details class="node-repos"><summary>查看结果</summary><div class="item-sub detail-body">${esc(clean)}</div></details>`
          : '';
      }
      const rows = runs
        .map((r) => {
          const st = TASK_STATUS_LABEL[r.status] || r.status;
          const res = stripNoise(r.result);
          const snippet = res ? `<div class="item-sub detail-body">${esc(res)}</div>` : '';
          return `
            <div class="run-entry">
              <div class="run-head">
                <span class="badge ${r.status === 'done' ? 'ok' : r.status === 'running' ? 'warn' : ''}">${esc(st)}</span>
                <span>${esc(fmtTime(r.updated_at))}</span>
              </div>
              ${snippet}
            </div>`;
        })
        .join('');
      return `<details class="node-repos"><summary>执行记录 (${runs.length})</summary>${rows}</details>`;
    }

    const FAILURE_KIND_LABEL = {
      env: '环境/依赖故障',
      auth: '认证失效',
      sandbox: '沙箱受阻',
      code_verify: '代码门禁失败',
      merge_conflict: '基线冲突',
      timeout: '执行超时',
      stuck: '死循环中止',
      agent: '执行异常',
    };

    function renderReceiptHtml(t) {
      const r = t?.receipt;
      if (!r || typeof r !== 'object') return '';
      const chips = [];
      if (r.outcome && r.outcome !== 'ok' && r.failure_kind && r.failure_kind !== 'none') {
        chips.push(`<span class="receipt-chip is-fail">${esc(FAILURE_KIND_LABEL[r.failure_kind] || r.failure_kind)}</span>`);
      }
      if (r.merged && r.head_commit) {
        chips.push(`<span class="receipt-chip is-ok">已合入 ${esc(r.base_branch || 'master')}@${esc(r.head_commit)}</span>`);
      } else if (r.branch_kept && r.branch) {
        chips.push(`<span class="receipt-chip is-warn">保留分支 ${esc(r.branch)}</span>`);
      }
      const gates = Array.isArray(r.gates) ? r.gates : [];
      for (const g of gates.slice(0, 8)) {
        const st = g.status === 'pass' ? 'is-ok' : g.status === 'skip' ? 'is-skip' : 'is-fail';
        const ic = g.status === 'pass' ? '✓' : g.status === 'skip' ? '⏭' : '✕';
        const titleAttr = g.error ? ` title="${esc(g.error)}"` : '';
        chips.push(`<span class="receipt-chip ${st}"${titleAttr}>${ic} ${esc(g.name)}</span>`);
      }
      if (!chips.length) return '';
      return `<div class="receipt-strip">${chips.join('')}</div>`;
    }

    function renderBlockedHtml(t) {
      if (!t) return '';
      if (t.status === 'pending' && t.sandbox === 'elevated') {
        return '<div class="sandbox-block-note">待确认单次放行：回复聊天中的 /approve 审批码或长按下方按钮后执行</div>';
      }
      if (t.status !== 'failed' || !t.blocked_reason) return '';
      return `<div class="sandbox-block-note">沙箱受阻：${esc(t.blocked_reason)}</div>`;
    }

    function taskActionsHtml(latest) {
      if (!latest) return [];
      const isOwner = latest.owner_id === uid;
      const isCrossUser = latest.requester_id !== latest.owner_id;
      const isPendingElev = latest.status === 'pending' && latest.sandbox === 'elevated';
      const actions = [];
      if (isOwner && !isPendingElev && (latest.status === 'pending' || latest.status === 'failed')) {
        actions.push(
          `<button type="button" class="sm primary" data-assign="${esc(latest.id)}">${latest.status === 'failed' ? '重试' : '派给节点'}</button>`,
        );
      }
      if (isOwner && !isCrossUser) {
        const canElevateNode = latest.node_id ? elevatedNodeIds.has(latest.node_id) : anyElevatedNode;
        if (isPendingElev && canElevateNode) {
          actions.push(`<button type="button" class="sm warn" data-elevate="${esc(latest.id)}">单次放行执行</button>`);
        } else if (latest.status === 'failed' && latest.blocked_reason && canElevateNode) {
          actions.push(`<button type="button" class="sm warn" data-elevate="${esc(latest.id)}">单次放行重试</button>`);
        }
      }
      if (isOwner && isCrossUser && latest.status !== 'done' && latest.status !== 'canceled') {
        actions.push(`<button type="button" class="sm" data-deliver="${esc(latest.id)}">交付结果</button>`);
      }
      if (latest.status === 'pending' || latest.status === 'running') {
        actions.push(`<button type="button" class="sm danger" data-cancel="${esc(latest.id)}">${isOwner ? '取消' : '撤回协作'}</button>`);
      }
      return actions;
    }

    function renderThreadCard(thr, { attention = false } = {}) {
      const runs = tasksByThread.get(thr.id) || [];
      const goal = goalByThread.get(thr.id) || null;
      const latest = runs.find((r) => r.status === 'running')
        || runs.find((r) => r.status === 'failed')
        || runs[0]
        || null;
      const preview = taskViews.get(latest)?.preview || cleanPreviewLine(thr.summary, 72);
      const previewHtml = preview ? `<div class="item-sub">${esc(preview)}</div>` : '';
      const updatedAt = latest?.updated_at || goal?.updated_at || thr.updated_at;
      const moreBtnHtml = `<button type="button" class="icon-btn thread-more-btn" data-thread-menu="${esc(thr.id)}" aria-label="话题操作"><svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><use href="#ic-more"/></svg></button>`;

      if (!attention) {
        const doneGoalHtml = goal ? renderGoalBox(goal) : '';
        return `
        <div class="item thread-card" role="button" tabindex="0" data-filter-thread="${esc(thr.id)}" data-thread-title="${esc(thr.title)}">
          <div class="item-head">
            <span class="thread-title-text">${esc(thr.title)}</span>
            <span class="thread-head-right">
              ${updatedAt ? `<span class="thread-time">${esc(fmtTime(updatedAt))}</span>` : ''}
              ${moreBtnHtml}
            </span>
          </div>
          ${previewHtml}
          ${doneGoalHtml}
        </div>`;
      }

      const isRunning = runs.some((r) => r.status === 'running') || goal?.status === 'active';
      const isPending = runs.some((r) => r.status === 'pending') || goal?.status === 'waiting';
      const isPendingElev = latest?.status === 'pending' && latest?.sandbox === 'elevated';
      let badgeText = '失败';
      let badgeCls = '';
      if (goal?.status === 'blocked') {
        badgeText = '目标受阻';
        badgeCls = 'danger';
      } else if (goal?.status === 'waiting') {
        badgeText = '等待中';
        badgeCls = 'warn';
      } else if (isRunning) {
        badgeText = goal ? `推进中 ${goal.iterations_used}/${goal.max_iterations}` : '执行中';
        badgeCls = 'warn';
      } else if (isPendingElev) {
        badgeText = '待放行';
        badgeCls = 'warn';
      } else if (isPending) {
        badgeText = '待处理';
        badgeCls = 'warn';
      }
      const actions = goal && isActiveGoal(goal) ? [] : taskActionsHtml(latest);

      return `
        <div class="item thread-card" role="button" tabindex="0" data-filter-thread="${esc(thr.id)}" data-thread-title="${esc(thr.title)}">
          <div class="item-head">
            <span class="thread-title-text">${esc(thr.title)}</span>
            <span class="thread-head-right">
              <span class="badge ${badgeCls}">${esc(badgeText)}</span>
              ${moreBtnHtml}
            </span>
          </div>
          ${renderGoalBox(goal)}
          ${renderReceiptHtml(latest)}
          ${renderBlockedHtml(latest)}
          ${goal ? '' : previewHtml}
          ${renderTaskProgress(latest)}
          ${actions.length ? `<div class="row">${actions.join('')}</div>` : ''}
        </div>`;
    }

    const isAttentionTask = (t) => !!t && (t.status === 'running' || t.status === 'pending' || t.status === 'failed');

    const attentionCards = [];
    const attentionThreadIds = new Set();
    for (const thr of threads) {
      const latest = tasksByThread.get(thr.id)?.[0];
      const goal = goalByThread.get(thr.id);
      if (isAttentionTask(latest) || isActiveGoal(goal)) {
        attentionThreadIds.add(thr.id);
        attentionCards.push(renderThreadCard(thr, { attention: true }));
      }
    }
    const activeThreads = threads.filter((thr) => thr.status !== 'archived');
    const archivedThreads = threads.filter((thr) => thr.status === 'archived');
    const idleThreads = activeThreads.filter((thr) => !attentionThreadIds.has(thr.id));

    const renderCollabCard = (t) => {
      const stLabel = TASK_STATUS_LABEL[t.status] || t.status;
      const { preview } = taskViews.get(t) || { preview: '' };
      const actions = taskActionsHtml(t);
      return `
        <div class="item">
          <div class="item-head">
            <span>${esc(t.title)}</span>
            <span class="badge ${t.status === 'done' ? 'ok' : t.status === 'running' || t.status === 'pending' ? 'warn' : ''}">${esc(stLabel)}</span>
          </div>
          <div class="thread-meta">同事协作 · ${esc(fmtTime(t.updated_at))}</div>
          ${preview ? `<div class="item-sub">${esc(preview)}</div>` : ''}
          ${renderTaskProgress(t)}
          ${renderRunsDetails([t])}
          ${actions.length ? `<div class="row">${actions.join('')}</div>` : ''}
        </div>`;
    };

    const doneCollabCards = [];
    for (const t of standaloneCollab) {
      const card = renderCollabCard(t);
      if (isAttentionTask(t)) attentionCards.push(card);
      else doneCollabCards.push(card);
    }

    // Legacy unthreaded self-tasks grouped cleanly by title (eliminates duplicate cards).
    const doneLegacyCards = [];
    for (const [title, runs] of legacyGroups.entries()) {
      const latest = runs[0];
      const isRunning = latest.status === 'running';
      const stLabel = TASK_STATUS_LABEL[latest.status] || latest.status;
      const metaParts = [];
      if (latest.node_id) metaParts.push(`节点 ${latest.node_id}`);
      if (runs.length > 1) metaParts.push(`${runs.length} 次执行`);
      if (latest.updated_at) metaParts.push(fmtTime(latest.updated_at));
      const { preview } = taskViews.get(latest) || { preview: '' };
      const actions = taskActionsHtml(latest);
      const card = `
        <div class="item">
          <div class="item-head">
            <span>${esc(title)}</span>
            <span class="badge ${latest.status === 'done' ? 'ok' : isRunning ? 'warn' : ''}">${esc(stLabel)}</span>
          </div>
          ${metaParts.length ? `<div class="thread-meta">${esc(metaParts.join(' · '))}</div>` : ''}
          ${renderBlockedHtml(latest)}
          ${preview ? `<div class="item-sub">${esc(preview)}</div>` : ''}
          ${renderTaskProgress(latest)}
          ${renderRunsDetails(runs)}
          ${actions.length ? `<div class="row">${actions.join('')}</div>` : ''}
        </div>`;
      if (isAttentionTask(latest)) attentionCards.push(card);
      else doneLegacyCards.push(card);
    }

    const attentionHtml = attentionCards.length
      ? `<section class="panel-card workbench-live"><h3><span>待处理 / 执行中 (${attentionCards.length})</span><span class="note">实时状态</span></h3>${attentionCards.join('')}</section>`
      : '';

    const visibleThreads = idleThreads.slice(0, 5);
    const moreThreads = idleThreads.slice(5);
    const threadBodyParts = [];
    if (visibleThreads.length) {
      threadBodyParts.push(visibleThreads.map((thr) => renderThreadCard(thr)).join(''));
    } else if (!attentionCards.length) {
      threadBodyParts.push('<p class="note">暂无历史话题，在对话中派发任务或讨论会自动生成</p>');
    }
    if (moreThreads.length) {
      threadBodyParts.push(
        `<details class="node-repos mt-10"><summary>更早话题 (${moreThreads.length})</summary><div class="mt-6">${moreThreads.map((thr) => renderThreadCard(thr)).join('')}</div></details>`,
      );
    }
    if (archivedThreads.length) {
      threadBodyParts.push(
        `<details class="node-repos mt-10" data-drawer-fold="archived-threads"${openFolds.has('archived-threads') ? ' open' : ''}><summary>已归档话题 (${archivedThreads.length})</summary><div class="mt-6">${archivedThreads.map((thr) => renderThreadCard(thr)).join('')}</div></details>`,
      );
    }
    const OUTBOUND_STATUS_META = {
      pending: { label: '待对方处理', cls: '' },
      running: { label: '对方执行中', cls: '' },
      done: { label: '对方已交付', cls: 'ok' },
      failed: { label: '未完成', cls: '' },
      canceled: { label: '已撤回', cls: '' },
    };

    const renderOutboundCollabCard = (t) => {
      const peerName =
        t.owner_name ||
        (state.contacts || []).find((c) => c.id === t.owner_id)?.display_name ||
        t.owner_id;
      const rawTopic =
        String(t.title || '').replace(/^来自\s+.+?\s+的协作：/, '').trim() ||
        cleanPreviewLine(t.instruction, 40) ||
        '协作事项';
      const stMeta = OUTBOUND_STATUS_META[t.status] || { label: TASK_STATUS_LABEL[t.status] || t.status, cls: '' };
      const waitNote = t.status === 'pending' || t.status === 'running' ? `等待 ${peerName} 处理` : `发给 ${peerName}`;
      const { preview } = taskViews.get(t) || { preview: '' };
      const actions = taskActionsHtml(t);
      return `
        <div class="item">
          <div class="item-head">
            <span>委派给 ${esc(peerName)}：${esc(rawTopic)}</span>
            <span class="badge ${esc(stMeta.cls)}">${esc(stMeta.label)}</span>
          </div>
          <div class="thread-meta">${esc(waitNote)} · ${esc(fmtTime(t.updated_at))}</div>
          ${preview ? `<div class="item-sub">${esc(preview)}</div>` : ''}
          ${renderTaskProgress(t)}
          ${renderRunsDetails([t])}
          ${actions.length ? `<div class="row">${actions.join('')}</div>` : ''}
        </div>`;
    };

    const outboundCollabCards = outboundCollab.map(renderOutboundCollabCard);

    const extraDoneCards = [...doneCollabCards, ...doneLegacyCards];
    if (extraDoneCards.length) {
      threadBodyParts.push(
        `<details class="node-repos mt-10"><summary>近期单次任务 (${extraDoneCards.length})</summary><div class="mt-6">${extraDoneCards.join('')}</div></details>`,
      );
    }
    if (outboundCollabCards.length) {
      threadBodyParts.push(
        `<details class="node-repos mt-10" data-drawer-fold="outbound-collab"${openFolds.has('outbound-collab') ? ' open' : ''}><summary>我发出的协作 (${outboundCollabCards.length})</summary><div class="mt-6">${outboundCollabCards.join('')}</div></details>`,
      );
    }
    const threadsSectionHtml = `
      <section class="panel-card">
        <h3><span>最近话题 (${activeThreads.length})</span><span class="note">右键或 ⋯ 管理</span></h3>
        ${threadBodyParts.join('')}
      </section>`;

    const hasActiveOrFailedCron = crons.some((c) => c.last_status === 'failed' || c.last_status === 'running');
    const cronsOpen = openFolds.has('crons') || hasActiveOrFailedCron;
    const rolesOpen = openFolds.has('roles');
    const roleEditorOpen = openFolds.has('role-editor');
    const nodesOpen = openFolds.has('nodes') || nodes.length === 0 || Boolean(ctx.lastInstallCmd);

    const cronsHtml = crons.length
      ? crons
          .map((c) => {
            const when = c.daily_time_cst ? `每天 ${c.daily_time_cst}` : `每 ${c.interval_minutes} 分钟`;
            const target = TARGET_LABEL[c.target] || c.target;
            const roleBadge = c.role ? `<span class="badge ok">${esc(c.role)}</span>` : '';
            const followupHtml = c.on_complete
              ? `<p class="note">完成后跟进：${esc(c.on_complete.length > 90 ? `${c.on_complete.slice(0, 90)}…` : c.on_complete)}</p>`
              : '';
            let runInfo = '';
            if (c.last_status === 'running') {
              runInfo = '<p class="note">执行中…</p>';
            } else if (c.last_status === 'ok') {
              runInfo = `<p class="note">上次执行成功 · ${esc(fmtTime(c.last_run_at))}</p>`;
            } else if (c.last_status === 'failed') {
              const retry = c.next_retry_at
                ? `，将于 ${esc(fmtTime(c.next_retry_at))} 重试`
                : '，已停止重试，等待下个周期';
              runInfo = `<p class="note cron-failed">连续失败 ${esc(String(c.fail_count))} 次${retry}：${esc(c.last_error)}</p>`;
            }
            return `
              <div class="item">
                <div class="item-head">
                  <span>${esc(when)}</span>
                  <div class="row mt-0">${roleBadge}<span class="badge">${esc(target)}</span></div>
                </div>
                ${compactTextHtml(c.instruction, 46, '查看完整指令')}
                ${followupHtml}
                ${runInfo}
                <div class="row"><button type="button" class="sm danger" data-del-cron="${esc(c.id)}">删除</button></div>
              </div>`;
          })
          .join('')
      : '<p class="note">暂无定时任务，直接对话即可创建</p>';

    bodyEl.innerHTML = `
      ${attentionHtml}
      ${threadsSectionHtml}

      <details class="panel-card drawer-fold" data-drawer-fold="crons"${cronsOpen ? ' open' : ''}>
        <summary><span>定时任务 (${crons.length})</span><span class="drawer-fold-meta">${hasActiveOrFailedCron ? '需关注' : '自动运行'}</span></summary>
        ${cronsHtml}
        <details class="node-repos mt-10">
          <summary>+ 手动添加定时</summary>
          <form id="add-cron-form" class="mt-6">
            <input type="text" name="instruction" placeholder="定时内容（如：汇总今日 GitLab 提交）" required>
            <div class="row">
              <input type="text" name="daily_time_cst" placeholder="每天 HH:MM" class="flex-1">
              <select name="target" class="w-kind">
                <option value="cloud">云端</option>
                <option value="cloud-node">云端节点</option>
                <option value="auto">自动</option>
              </select>
              <button type="submit" class="primary sm">添加</button>
            </div>
          </form>
        </details>
      </details>

      ${rolesCardHtml(roles, nodes, { foldable: true, open: rolesOpen, openEditor: roleEditorOpen })}

      ${nodesCardHtml(nodes, { foldable: true, open: nodesOpen, lastInstallCmd: ctx.lastInstallCmd })}`;

    for (const id of taskTimers.keys()) {
      if (!runningIds.has(id)) taskTimers.delete(id);
    }
    updateTaskElapsed();
    if (runningIds.size && elapsedTimer === null) elapsedTimer = setInterval(updateTaskElapsed, 1000);
    if (!runningIds.size) stopTaskElapsed();

    bodyEl.querySelectorAll('[data-assign]').forEach((b) => {
      b.onclick = async () => {
        try {
          await api(`/api/tasks/${b.dataset.assign}/action`, { method: 'POST', body: { action: 'assign_node' } });
          showToast('已派发给节点');
          await onRefresh();
        } catch (err) {
          showToast(err.message);
        }
      };
    });
    bodyEl.querySelectorAll('[data-elevate]').forEach((b) => {
      bindHoldAction(
        b,
        async () => {
          try {
            await api(`/api/tasks/${b.dataset.elevate}/action`, { method: 'POST', body: { action: 'retry_elevated' } });
            showToast('已批准单次放行');
            await onRefresh();
          } catch (err) {
            showToast(err.message);
          }
        },
        { shortHint: '请长按确认仅本次放行' },
      );
    });
    bodyEl.querySelectorAll('[data-deliver]').forEach((b) => {
      b.onclick = () => {
        const tid = b.dataset.deliver;
        const card = b.closest('.item');
        if (!card) return;
        let box = card.querySelector('.collab-deliver-box');
        if (box) {
          box.querySelector('input')?.focus();
          return;
        }
        box = document.createElement('div');
        box.className = 'decision-deliver-row collab-deliver-box mt-6';
        box.innerHTML = `<input type="text" class="decision-deliver-input" placeholder="输入交付结论…"><button type="button" class="sm primary">确认交付</button>`;
        card.appendChild(box);
        const inp = box.querySelector('input');
        const okBtn = box.querySelector('button');
        inp?.focus();
        const submit = async () => {
          const result = String(inp?.value || '').trim();
          if (!result) {
            showToast('请先填写交付结果', { tone: 'warn' });
            inp?.focus();
            return;
          }
          try {
            await api(`/api/tasks/${tid}/action`, {
              method: 'POST',
              body: { action: 'deliver', result },
            });
            showToast('已交付');
            await onRefresh();
          } catch (err) {
            showToast(err.message);
          }
        };
        okBtn.onclick = submit;
        inp.onkeydown = (ev) => {
          if (ev.key === 'Enter' && !ev.isComposing) {
            ev.preventDefault();
            submit();
          } else if (ev.key === 'Escape') {
            box.remove();
          }
        };
      };
    });
    bodyEl.querySelectorAll('[data-cancel]').forEach((b) => {
      bindHoldAction(
        b,
        async () => {
          try {
            await api(`/api/tasks/${b.dataset.cancel}/action`, { method: 'POST', body: { action: 'cancel' } });
            showToast('任务已取消');
            await onRefresh();
          } catch (err) {
            showToast(err.message);
          }
        },
        { shortHint: '请长按「取消」确认中止任务' },
      );
    });

    function startRenameThread(cardEl, thr) {
      const titleEl = cardEl?.querySelector('.thread-title-text');
      if (!titleEl) return;
      const prevTitle = thr.title || '';
      const input = document.createElement('input');
      input.type = 'text';
      input.className = 'thread-rename-input';
      input.value = prevTitle;
      input.maxLength = 80;
      input.setAttribute('aria-label', '重命名话题');
      titleEl.replaceWith(input);
      input.focus();
      input.select();

      let finished = false;
      const finish = async (commit) => {
        if (finished) return;
        finished = true;
        const nextTitle = input.value.trim();
        const span = document.createElement('span');
        span.className = 'thread-title-text';
        span.textContent = commit && nextTitle ? nextTitle : prevTitle;
        input.replaceWith(span);
        if (!commit || !nextTitle || nextTitle === prevTitle) return;
        try {
          await api(`/api/threads/${encodeURIComponent(thr.id)}`, {
            method: 'PUT',
            body: { title: nextTitle },
          });
          showToast(`话题已重命名为「${nextTitle}」`);
          await onRefresh();
        } catch (err) {
          showToast(err.message);
        }
      };
      input.addEventListener('click', (ev) => ev.stopPropagation());
      input.addEventListener('keydown', (ev) => {
        if (ev.key === 'Enter' && !ev.isComposing) {
          ev.preventDefault();
          finish(true);
        } else if (ev.key === 'Escape') {
          ev.preventDefault();
          ev.stopPropagation();
          finish(false);
        }
      });
      input.addEventListener('blur', () => finish(true));
    }

    function openThreadContextMenu(thr, cardEl, pos) {
      const isArchived = thr.status === 'archived';
      const nextStatus = isArchived ? 'active' : 'archived';
      const prevStatus = thr.status || 'active';
      openContextMenu({
        ...pos,
        items: [
          {
            label: '筛选该话题对话',
            icon: '#ic-chat',
            onSelect: () => onFilterThread?.(thr.id, thr.title),
          },
          {
            label: '重命名话题',
            icon: '#ic-edit',
            onSelect: () => startRenameThread(cardEl, thr),
          },
          {
            label: isArchived ? '恢复为活跃话题' : '归档话题',
            icon: '#ic-archive',
            onSelect: async () => {
              try {
                await api(`/api/threads/${encodeURIComponent(thr.id)}`, {
                  method: 'PUT',
                  body: { status: nextStatus },
                });
                await onRefresh();
                showToast(isArchived ? `已恢复「${thr.title}」` : `已归档「${thr.title}」`, {
                  tone: 'success',
                  action: {
                    label: '撤销',
                    onClick: async () => {
                      await api(`/api/threads/${encodeURIComponent(thr.id)}`, {
                        method: 'PUT',
                        body: { status: prevStatus },
                      });
                      await onRefresh();
                    },
                  },
                });
              } catch (err) {
                showToast(err.message);
              }
            },
          },
          { separator: true },
          {
            label: '删除话题记录',
            icon: '#ic-close',
            danger: true,
            onSelect: async () => {
              try {
                await api(`/api/threads/${encodeURIComponent(thr.id)}`, { method: 'DELETE' });
                onClearThread?.(thr.id);
                showToast('话题已删除');
                await onRefresh();
              } catch (err) {
                showToast(err.message);
              }
            },
          },
        ],
      });
    }

    bodyEl.querySelectorAll('[data-thread-menu]').forEach((btn) => {
      btn.onclick = (ev) => {
        ev.stopPropagation();
        const tid = btn.dataset.threadMenu;
        const thr = threads.find((t) => t.id === tid);
        const cardEl = btn.closest('.thread-card');
        if (thr && cardEl) openThreadContextMenu(thr, cardEl, { anchorEl: btn });
      };
    });

    bodyEl.querySelectorAll('[data-filter-thread]').forEach((el) => {
      el.onclick = (ev) => {
        if (ev.target.closest('button, a, details, summary, input, select')) return;
        onFilterThread?.(el.dataset.filterThread, el.dataset.threadTitle);
      };
      el.oncontextmenu = (ev) => {
        const thr = threads.find((t) => t.id === el.dataset.filterThread);
        if (!thr) return;
        ev.preventDefault();
        openThreadContextMenu(thr, el, { x: ev.clientX, y: ev.clientY });
      };
      el.onkeydown = (ev) => {
        if ((ev.key === 'Enter' || ev.key === ' ') && ev.target === el) {
          ev.preventDefault();
          onFilterThread?.(el.dataset.filterThread, el.dataset.threadTitle);
        }
      };
    });
    bodyEl.querySelectorAll('[data-goal-action]').forEach((b) => {
      b.onclick = async (ev) => {
        ev.stopPropagation();
        const gid = b.dataset.goalId;
        const action = b.dataset.goalAction;
        const choice = b.dataset.goalChoice || '';
        if (!gid || !action) return;
        playTap();
        b.disabled = true;
        try {
          await api(`/api/goals/${encodeURIComponent(gid)}/action`, {
            method: 'POST',
            body: choice ? { action, note: choice } : { action },
          });
          const labels = {
            approve: '目标已启动推进',
            resume: choice ? `已选择「${choice}」，继续推进` : '已恢复目标推进',
            pause: '目标已暂停',
            complete: '已确认验收完成',
            cancel: '目标已取消',
          };
          showToast(labels[action] || '目标已更新');
          await onRefresh();
        } catch (err) {
          b.disabled = false;
          showToast(err.message);
        }
      };
    });
    bodyEl.querySelectorAll('[data-del-cron]').forEach((b) => {
      b.onclick = async () => {
        await api(`/api/automation/crons/${b.dataset.delCron}`, { method: 'DELETE' });
        await onRefresh();
      };
    });
    document.getElementById('add-cron-form').onsubmit = async (ev) => {
      ev.preventDefault();
      const fd = new FormData(ev.target);
      const daily = String(fd.get('daily_time_cst') || '').trim();
      try {
        await api('/api/automation/crons', {
          method: 'POST',
          body: {
            instruction: fd.get('instruction'),
            daily_time_cst: daily || null,
            interval_minutes: 60,
            target: fd.get('target'),
          },
        });
        showToast('定时任务已创建');
        await onRefresh();
      } catch (err) {
        showToast(err.message);
      }
    };
    document.getElementById('chat-tune-roles')?.addEventListener('click', () => {
      onPromptChat?.('帮我配置军团角色：');
    });
    const roleForm = document.getElementById('role-editor-form');
    const fillRoleEditorForm = (data) => {
      if (!roleForm || !data) return;
      roleForm.elements.name.value = data.name || '';
      roleForm.elements.description.value = data.description || '';
      roleForm.elements.agent.value = data.agent || '';
      roleForm.elements.model.value = data.model || '';
      roleForm.elements.node_id.value = data.node_id || '';
      roleForm.elements.prompt.value = data.prompt || '';
      const eff = data.effort || '';
      const sb = data.sandbox || '';
      roleForm.querySelectorAll('input[name="effort"]').forEach((r) => {
        r.checked = r.value === eff;
      });
      roleForm.querySelectorAll('input[name="sandbox"]').forEach((r) => {
        r.checked = r.value === sb;
      });
    };
    bodyEl.querySelectorAll('[data-role-preset]').forEach((btn) => {
      btn.onclick = () => {
        const preset = ROLE_PRESETS[btn.dataset.rolePreset];
        if (!preset) return;
        playTap();
        fillRoleEditorForm(preset);
      };
    });
    document.getElementById('role-editor-reset')?.addEventListener('click', () => {
      playTap();
      fillRoleEditorForm({
        name: '',
        description: '',
        agent: '',
        model: '',
        effort: '',
        sandbox: '',
        node_id: '',
        prompt: '',
      });
    });
    bodyEl.querySelectorAll('[data-use-role]').forEach((b) => {
      b.onclick = () => {
        playTap();
        onPromptChat?.(`/node --role ${b.dataset.useRole} `);
      };
    });
    bodyEl.querySelectorAll('[data-edit-role]').forEach((b) => {
      b.onclick = () => {
        const target = (state.roles || []).find((r) => r.name === b.dataset.editRole);
        if (!target) return;
        playTap();
        const rolesCard = document.getElementById('roles-card');
        const editorFold = document.getElementById('role-editor-fold');
        if (rolesCard) rolesCard.open = true;
        if (editorFold) editorFold.open = true;
        fillRoleEditorForm(target);
        roleForm?.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
        roleForm?.elements?.description?.focus();
      };
    });
    if (roleForm) {
      roleForm.onsubmit = async (ev) => {
        ev.preventDefault();
        const fd = new FormData(roleForm);
        const rawName = String(fd.get('name') || '').trim().toLowerCase();
        if (!/^[a-z0-9_][a-z0-9_-]{0,31}$/.test(rawName)) {
          showToast('角色名需为 1..32 位英文/数字/下划线或连字符，且不能以 - 开头');
          return;
        }
        try {
          await api(`/api/roles/${encodeURIComponent(rawName)}`, {
            method: 'PUT',
            body: {
              description: String(fd.get('description') || '').trim(),
              agent: String(fd.get('agent') || '').trim(),
              model: String(fd.get('model') || '').trim(),
              effort: String(fd.get('effort') || '').trim(),
              sandbox: String(fd.get('sandbox') || '').trim(),
              node_id: String(fd.get('node_id') || '').trim(),
              prompt: String(fd.get('prompt') || '').trim(),
            },
          });
          showToast(`已保存军团角色：${rawName}`);
          await onRefresh();
        } catch (err) {
          showToast(err.message);
        }
      };
    }
    bodyEl.querySelectorAll('[data-del-role]').forEach((b) => {
      b.onclick = async () => {
        try {
          await api(`/api/roles/${encodeURIComponent(b.dataset.delRole)}`, { method: 'DELETE' });
          showToast('军团角色已删除');
          await onRefresh();
        } catch (err) {
          showToast(err.message);
        }
      };
    });
    bindNodeHandlers(bodyEl, { onRefresh, setLastInstallCmd: (cmd) => { ctx.lastInstallCmd = cmd; } });
  }


  return { renderTasksTab, stopTaskElapsed };
}
