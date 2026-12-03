// Composer thread/sandbox status tab and proactive decision Action Deck.
import { api, esc, showToast } from './api.js';
import { playTap, playToggle } from './sound.js';
import { bindHoldAction } from './ui.js';
import { nodeIsolationSummary, parseNodeCaps } from './chat-helpers.js';

export function createActionDeckController({
  state,
  actionDeckEl,
  statusThreadWrap,
  statusThreadBtn,
  threadMenuEl,
  statusSandboxChip,
  threadFilterTitle,
  clearThreadFilterBtn,
  getActiveThread,
  clearActiveThread,
  setThreadFilter,
  primaryNode,
  onRefresh,
}) {
  function closeThreadMenu() {
    if (!threadMenuEl || !statusThreadBtn) return;
    threadMenuEl.classList.add('hide');
    statusThreadBtn.setAttribute('aria-expanded', 'false');
  }


  function renderStatusTab() {
    const activeThread = getActiveThread();
    const activeThreads = (state.threads || []).filter((t) => t.status !== 'archived');
    if (threadFilterTitle) {
      if (activeThread) {
        threadFilterTitle.textContent = `话题：${activeThread.title}`;
      } else {
        threadFilterTitle.textContent = activeThreads.length
          ? `全部对话 · ${activeThreads.length} 话题`
          : '全部对话';
      }
    }
    clearThreadFilterBtn?.classList.toggle('hide', !activeThread);
    statusThreadWrap?.classList.toggle('is-filtered', Boolean(activeThread));

    if (threadMenuEl) {
      const opts = [
        `<button type="button" class="engine-menu-opt${!activeThread ? ' on' : ''}" role="menuitemradio" aria-checked="${!activeThread ? 'true' : 'false'}" data-pick-thread=""><span>全部对话（全局流）</span><span class="engine-menu-check">${!activeThread ? '✓' : ''}</span></button>`,
        ...activeThreads.slice(0, 8).map((t) => {
          const on = activeThread?.id === t.id;
          return `<button type="button" class="engine-menu-opt${on ? ' on' : ''}" role="menuitemradio" aria-checked="${on ? 'true' : 'false'}" data-pick-thread="${esc(t.id)}" data-thread-title="${esc(t.title)}"><span>${esc(t.title)}</span><span class="engine-menu-opt-meta"><span class="engine-menu-scope">${t.turn_count || 0}轮</span><span class="engine-menu-check">${on ? '✓' : ''}</span></span></button>`;
        }),
      ];
      threadMenuEl.innerHTML = `<div class="engine-menu-head"><span>切换对话范围</span></div>${opts.join('')}`;
      threadMenuEl.querySelectorAll('[data-pick-thread]').forEach((btn) => {
        btn.onclick = (ev) => {
          ev.stopPropagation();
          const tid = btn.dataset.pickThread;
          const title = btn.dataset.threadTitle || tid;
          closeThreadMenu();
          playTap();
          if (!tid) {
            clearActiveThread();
          } else {
            setThreadFilter(tid, title);
          }
        };
      });
    }

    if (statusSandboxChip) {
      const node = primaryNode();
      if (!node) {
        statusSandboxChip.classList.add('hide');
        statusSandboxChip.textContent = '';
      } else {
        const caps = parseNodeCaps(node.capabilities);
        const iso = nodeIsolationSummary(caps) || '工作区沙箱';
        statusSandboxChip.textContent = iso;
        statusSandboxChip.classList.toggle('is-warn', iso === '全宿主机权限');
        statusSandboxChip.classList.remove('hide');
      }
    }
  }

  statusThreadBtn?.addEventListener('click', (ev) => {
    ev.stopPropagation();
    if (!threadMenuEl) return;
    const open = threadMenuEl.classList.contains('hide');
    threadMenuEl.classList.toggle('hide', !open);
    statusThreadBtn.setAttribute('aria-expanded', String(open));
    playToggle(open);
  });

  function renderActionDeck() {
    if (!actionDeckEl) return;
    const uid = state.user?.id;
    if (!uid) {
      actionDeckEl.classList.add('hide');
      actionDeckEl.innerHTML = '';
      return;
    }
    const nodes = state.nodes || [];
    const elevatedNodeIds = new Set(
      nodes.filter((n) => parseNodeCaps(n.capabilities).elevated === '1').map((n) => n.id),
    );
    const anyElevated = elevatedNodeIds.size > 0;
    const tasks = (state.tasks || []).filter(
      (t) => t.owner_id === uid && (!getActiveThread() || t.thread_id === getActiveThread().id),
    );
    const tasksByGoal = new Map();
    for (const t of state.tasks || []) {
      if (t.goal_id) {
        if (!tasksByGoal.has(t.goal_id)) tasksByGoal.set(t.goal_id, []);
        tasksByGoal.get(t.goal_id).push(t);
      }
    }
    const activeThreadId = getActiveThread()?.id || null;
    const activeGoals = (state.goals || []).filter(
      (g) => (g.status === 'active' || g.status === 'waiting' || g.status === 'blocked')
        && (!activeThreadId || g.thread_id === activeThreadId),
    );

    const actionable = [];
    for (const g of activeGoals.slice(0, 2)) {
      actionable.push({ kind: 'goal', goal: g });
    }
    for (const t of tasks) {
      const isElevPending = t.requester_id === uid && t.status === 'pending' && t.sandbox === 'elevated';
      const isBlockedFail = t.requester_id === uid && t.status === 'failed' && Boolean(t.blocked_reason);
      const isCollab = t.requester_id !== uid && (t.status === 'pending' || t.status === 'running');
      if (isElevPending || isBlockedFail) {
        actionable.push({ kind: 'elev', task: t });
      } else if (isCollab) {
        actionable.push({ kind: 'collab', task: t });
      }
      if (actionable.length >= 4) break;
    }

    if (!actionable.length) {
      actionDeckEl.classList.add('hide');
      actionDeckEl.innerHTML = '';
      return;
    }

    const FACT_ICON = { receipt: '✓', evidence: '◈', work_order: '▶', review: '◎', human: '★', note: '·' };
    const FK_MAP = {
      env: '环境故障',
      auth: '认证失效',
      sandbox: '沙箱受阻',
      code_verify: '代码门禁失败',
      merge_conflict: '基线冲突',
      timeout: '执行超时',
      stuck: '死循环',
    };

    actionDeckEl.innerHTML = actionable
      .map(({ kind, task: t, goal: g }) => {
        if (kind === 'goal') {
          const gTasks = tasksByGoal.get(g.id) || [];
          const liveTask = gTasks.find((x) => x.status === 'running') || gTasks[0] || null;
          const isRunningLive = liveTask?.status === 'running';
          const latestReceiptFact = [...(g.facts || [])].reverse().find((f) => f.kind === 'receipt');
          const liveReceipt = isRunningLive
            ? null
            : ((latestReceiptFact?.payload && typeof latestReceiptFact.payload === 'object')
              ? latestReceiptFact.payload
              : (liveTask?.receipt && typeof liveTask.receipt === 'object' ? liveTask.receipt : null));
          const receiptBits = [];
          if (liveReceipt) {
            if (liveReceipt.outcome !== 'ok' && liveReceipt.failure_kind && liveReceipt.failure_kind !== 'none') {
              receiptBits.push(`<span class="receipt-chip is-fail">${esc(FK_MAP[liveReceipt.failure_kind] || liveReceipt.failure_kind)}</span>`);
            }
            if (liveReceipt.branch_kept && liveReceipt.branch) {
              receiptBits.push(`<span class="receipt-chip is-warn">已保留分支 ${esc(liveReceipt.branch)}</span>`);
            }
            for (const gate of (liveReceipt.gates || []).slice(0, 6)) {
              const cls = gate.status === 'pass' ? 'is-ok' : gate.status === 'skip' ? 'is-skip' : 'is-fail';
              const ic = gate.status === 'pass' ? '✓' : gate.status === 'skip' ? '⏭' : '✕';
              receiptBits.push(`<span class="receipt-chip ${cls}"${gate.error ? ` title="${esc(gate.error)}"` : ''}>${ic} ${esc(gate.name)}</span>`);
            }
          }
          const receiptRowHtml = receiptBits.length ? `<div class="receipt-strip">${receiptBits.join('')}</div>` : '';
          const tailLines = String(liveTask?.log_tail || '')
            .split(/\r?\n/)
            .map((s) => s.trim())
            .filter(Boolean);
          const lastTail = tailLines.length ? tailLines[tailLines.length - 1] : '';
          const liveStage = String(liveTask?.stage || '').trim();
          const liveBits = [];
          if (liveTask?.role) liveBits.push(liveTask.role);
          if (liveStage) liveBits.push(liveStage);
          if (lastTail) liveBits.push(lastTail);
          const liveLine = liveTask?.status === 'running'
            ? (liveBits.join(' · ') || `正在执行：${liveTask.title}`)
            : (g.status === 'active' ? '大脑正在基于结构化事实决策下一步…' : '');

          const decision = liveTask?.status === 'running' ? null : (g.pending_decision || null);
          const dKind = decision?.kind || '';
          const BADGE_BY_KIND = {
            start: { text: '待启动', cls: 'warn', card: 'is-warn' },
            signoff: { text: '待你验收', cls: 'warn', card: 'is-warn' },
            decision: { text: '待你拍板', cls: 'warn', card: 'is-warn' },
            paused: { text: '已暂停', cls: 'warn', card: 'is-warn' },
            blocked: { text: '受阻熔断', cls: 'danger', card: 'is-warn' },
          };
          let badgeText = `推进中 ${g.iterations_used}/${g.max_iterations}`;
          let badgeCls = '';
          let cardCls = 'is-info';
          if (decision && BADGE_BY_KIND[dKind]) {
            badgeText = BADGE_BY_KIND[dKind].text;
            badgeCls = BADGE_BY_KIND[dKind].cls;
            cardCls = BADGE_BY_KIND[dKind].card;
          } else if (g.status === 'blocked') {
            badgeText = '受阻熔断';
            badgeCls = 'danger';
            cardCls = 'is-warn';
          } else if (g.status === 'waiting') {
            badgeText = liveTask?.status === 'running'
              ? `节点执行中 · 工单 ${g.work_orders_used}/${g.max_work_orders}`
              : '等待处理';
            badgeCls = 'warn';
            cardCls = liveTask?.status === 'running' ? 'is-info' : 'is-warn';
          }
          const promptText = decision?.prompt
            || (g.status === 'blocked' ? g.block_reason : (g.status === 'waiting' && liveTask?.status !== 'running' ? g.waiting_reason : ''));
          const contextText = decision?.context || '';
          const choiceOpts = Array.isArray(decision?.options) ? decision.options.filter(Boolean).slice(0, 4) : [];

          const pills = [
            `<span class="deck-goal-pill">Tier ${esc(String(g.risk_tier ?? 1))}</span>`,
            `<span class="deck-goal-pill">轮次 ${esc(String(g.iterations_used || 0))}/${esc(String(g.max_iterations || 0))}</span>`,
            `<span class="deck-goal-pill">工单 ${esc(String(g.work_orders_used || 0))}/${esc(String(g.max_work_orders || 0))}</span>`,
          ];
          if (g.artifact_branch) {
            pills.push(`<span class="deck-goal-pill is-branch">${esc(g.artifact_branch)}</span>`);
          }
          const needsHumanInput = Boolean(decision) && dKind !== 'start';
          const placeholderByKind = {
            signoff: '如需打回修改，在此输入具体修改意见…',
            decision: choiceOpts.length ? '或输入你的自定义指示…' : '输入你的决定或补充指示…',
            blocked: '可选：说明已修复环境/问题或补充新指示…',
            paused: '可选：输入下一步指示或验收备注…',
          };
          const noteRowHtml = needsHumanInput
            ? `<div class="decision-deliver-row"><input type="text" class="decision-deliver-input" data-deck-goal-note="${esc(g.id)}" placeholder="${esc(placeholderByKind[dKind] || '可选：补充指示…')}"></div>`
            : '';
          const choiceRowHtml = choiceOpts.length
            ? `<div class="deck-goal-choices">${choiceOpts.map((opt) => `<button type="button" class="sm primary deck-choice-btn" data-deck-goal="${esc(g.id)}" data-deck-goal-act="resume" data-deck-goal-choice="${esc(opt)}">${esc(opt)}</button>`).join('')}</div>`
            : '';
          const btns = [];
          if (decision) {
            if (dKind === 'start') {
              btns.push(`<button type="button" class="sm primary" data-deck-goal="${esc(g.id)}" data-deck-goal-act="approve">开始执行</button>`);
              btns.push(`<button type="button" class="sm danger" data-deck-goal="${esc(g.id)}" data-deck-goal-act="cancel">取消目标</button>`);
            } else if (dKind === 'signoff') {
              btns.push(`<button type="button" class="sm primary" data-deck-goal="${esc(g.id)}" data-deck-goal-act="complete">确认验收完成</button>`);
              btns.push(`<button type="button" class="sm" data-deck-goal="${esc(g.id)}" data-deck-goal-act="resume">提意见打回修改</button>`);
              btns.push(`<button type="button" class="sm danger" data-deck-goal="${esc(g.id)}" data-deck-goal-act="cancel">取消目标</button>`);
            } else if (dKind === 'decision') {
              btns.push(`<button type="button" class="sm${choiceOpts.length ? '' : ' primary'}" data-deck-goal="${esc(g.id)}" data-deck-goal-act="resume">${choiceOpts.length ? '按上方输入继续' : '回复并继续'}</button>`);
              if ((g.facts || []).length > 0) {
                btns.push(`<button type="button" class="sm" data-deck-goal="${esc(g.id)}" data-deck-goal-act="complete">直接验收完成</button>`);
              }
              btns.push(`<button type="button" class="sm danger" data-deck-goal="${esc(g.id)}" data-deck-goal-act="cancel">取消目标</button>`);
            } else if (dKind === 'blocked') {
              btns.push(`<button type="button" class="sm primary" data-deck-goal="${esc(g.id)}" data-deck-goal-act="resume">已处理，恢复推进</button>`);
              btns.push(`<button type="button" class="sm danger" data-deck-goal="${esc(g.id)}" data-deck-goal-act="cancel">放弃目标</button>`);
            } else {
              btns.push(`<button type="button" class="sm primary" data-deck-goal="${esc(g.id)}" data-deck-goal-act="resume">继续推进</button>`);
              if ((g.facts || []).length > 0) {
                btns.push(`<button type="button" class="sm" data-deck-goal="${esc(g.id)}" data-deck-goal-act="complete">确认验收完成</button>`);
              }
              btns.push(`<button type="button" class="sm danger" data-deck-goal="${esc(g.id)}" data-deck-goal-act="cancel">取消目标</button>`);
            }
          } else {
            btns.push(`<button type="button" class="sm" data-deck-goal="${esc(g.id)}" data-deck-goal-act="pause">暂停推进</button>`);
            btns.push(`<button type="button" class="sm danger" data-deck-goal="${esc(g.id)}" data-deck-goal-act="cancel">取消目标</button>`);
          }
          return `
            <div class="decision-card ${cardCls} deck-goal-card" data-decision-id="${esc(g.id)}">
              <div class="decision-head">
                <span class="decision-title"><svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><use href="#ic-tasks"/></svg><span>${esc(g.title)}</span></span>
                <span class="badge ${badgeCls}">${esc(badgeText)}</span>
              </div>
              ${promptText ? `<div class="deck-goal-prompt">${esc(promptText)}</div>` : ''}
              ${contextText ? `<div class="deck-goal-context">${esc(contextText)}</div>` : ''}
              ${receiptRowHtml}
              ${liveLine ? `<div class="deck-goal-live">${esc(liveLine.slice(0, 140))}</div>` : ''}
              <div class="deck-goal-pills">${pills.join('')}</div>
              ${choiceRowHtml}
              ${noteRowHtml}
              ${btns.length ? `<div class="row mt-6">${btns.join('')}</div>` : ''}
            </div>`;
        }
        if (kind === 'elev') {
          const canElev = t.node_id ? elevatedNodeIds.has(t.node_id) : anyElevated;
          const badgeText = t.status === 'pending' ? '待单次放行' : '沙箱受阻';
          const reason = t.blocked_reason || t.instruction || '';
          const elevLabel = t.status === 'pending' ? '单次放行执行' : '单次放行重试';
          return `
            <div class="decision-card is-warn" data-decision-id="${esc(t.id)}">
              <div class="decision-head">
                <span class="decision-title"><svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><use href="#ic-shield"/></svg><span>${esc(t.title)}</span></span>
                <span class="badge warn">${esc(badgeText)}</span>
              </div>
              ${reason ? `<div class="decision-sub">${esc(reason.slice(0, 140))}</div>` : ''}
              <div class="row">
                ${canElev ? `<button type="button" class="sm warn" data-deck-elevate="${esc(t.id)}">${esc(elevLabel)}</button>` : ''}
                ${t.status === 'failed' ? `<button type="button" class="sm primary" data-deck-assign="${esc(t.id)}">普通重试</button>` : ''}
                <button type="button" class="sm danger" data-deck-cancel="${esc(t.id)}">取消</button>
              </div>
            </div>`;
        }
        return `
          <div class="decision-card is-info" data-decision-id="${esc(t.id)}">
            <div class="decision-head">
              <span class="decision-title"><svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><use href="#ic-contacts"/></svg><span>${esc(t.title)}</span></span>
              <span class="badge">${t.status === 'running' ? '执行中' : '同事协作'}</span>
            </div>
            ${t.instruction ? `<div class="decision-sub">${esc(t.instruction.slice(0, 140))}</div>` : ''}
            <div class="decision-deliver-row">
              <input type="text" class="decision-deliver-input" data-deck-deliver-input="${esc(t.id)}" placeholder="输入交付结论或处理结果…">
              <button type="button" class="sm primary" data-deck-deliver="${esc(t.id)}">交付结果</button>
            </div>
            <div class="row">
              ${t.status === 'pending' ? `<button type="button" class="sm" data-deck-assign="${esc(t.id)}">派给节点</button>` : ''}
              <button type="button" class="sm danger" data-deck-cancel="${esc(t.id)}">取消</button>
            </div>
          </div>`;
      })
      .join('');
    actionDeckEl.classList.remove('hide');

    actionDeckEl.querySelectorAll('[data-deck-goal-act]').forEach((b) => {
      b.onclick = async () => {
        const gid = b.dataset.deckGoal;
        const action = b.dataset.deckGoalAct;
        if (!gid || !action) return;
        const choice = b.dataset.deckGoalChoice || '';
        const noteInput = actionDeckEl.querySelector(`[data-deck-goal-note="${CSS.escape(gid)}"]`);
        const note = choice || noteInput?.value?.trim() || undefined;
        playTap();
        b.disabled = true;
        try {
          await api(`/api/goals/${encodeURIComponent(gid)}/action`, {
            method: 'POST',
            body: note ? { action, note } : { action },
          });
          const labels = {
            approve: '目标已启动推进',
            resume: choice ? `已选择「${choice}」，继续推进` : '已提交指示，继续推进',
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
    actionDeckEl.querySelectorAll('[data-deck-elevate]').forEach((b) => {
      bindHoldAction(
        b,
        async () => {
          try {
            await api(`/api/tasks/${encodeURIComponent(b.dataset.deckElevate)}/action`, {
              method: 'POST',
              body: { action: 'retry_elevated' },
            });
            showToast('已批准单次放行');
            await onRefresh();
          } catch (err) {
            showToast(err.message);
          }
        },
        { shortHint: '请长按确认仅本次放行' },
      );
    });
    actionDeckEl.querySelectorAll('[data-deck-cancel]').forEach((b) => {
      bindHoldAction(
        b,
        async () => {
          try {
            await api(`/api/tasks/${encodeURIComponent(b.dataset.deckCancel)}/action`, {
              method: 'POST',
              body: { action: 'cancel' },
            });
            showToast('任务已取消');
            await onRefresh();
          } catch (err) {
            showToast(err.message);
          }
        },
        { shortHint: '请长按「取消」确认中止任务' },
      );
    });
    actionDeckEl.querySelectorAll('[data-deck-assign]').forEach((b) => {
      b.onclick = async () => {
        try {
          await api(`/api/tasks/${encodeURIComponent(b.dataset.deckAssign)}/action`, {
            method: 'POST',
            body: { action: 'assign_node' },
          });
          showToast('已派发给节点');
          await onRefresh();
        } catch (err) {
          showToast(err.message);
        }
      };
    });
    actionDeckEl.querySelectorAll('[data-deck-deliver]').forEach((b) => {
      b.onclick = async () => {
        const tid = b.dataset.deckDeliver;
        const input = actionDeckEl.querySelector(`[data-deck-deliver-input="${CSS.escape(tid)}"]`);
        const result = String(input?.value || '').trim();
        if (!result) {
          showToast('请先填写交付结果内容', { tone: 'warn' });
          input?.focus();
          return;
        }
        try {
          await api(`/api/tasks/${encodeURIComponent(tid)}/action`, {
            method: 'POST',
            body: { action: 'deliver', result },
          });
          showToast('协作结果已交付');
          await onRefresh();
        } catch (err) {
          showToast(err.message);
        }
      };
    });
  }


  return { closeThreadMenu, renderStatusTab, renderActionDeck };
}
