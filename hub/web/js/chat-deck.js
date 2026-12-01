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
    const taskById = new Map((state.tasks || []).map((t) => [t.id, t]));
    const activeThreadId = getActiveThread()?.id || null;
    const activeChains = (state.chains || []).filter(
      (c) => (c.status === 'running' || c.status === 'paused' || c.status === 'pending_approval')
        && (!activeThreadId || c.thread_id === activeThreadId),
    );

    const actionable = [];
    for (const ch of activeChains.slice(0, 2)) {
      actionable.push({ kind: 'chain', chain: ch });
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

    const CHAIN_STEP_ICON = { done: '✓', running: '●', failed: '✕', canceled: '⏭', pending: '○' };

    actionDeckEl.innerHTML = actionable
      .map(({ kind, task: t, chain: ch }) => {
        if (kind === 'chain') {
          const steps = ch.steps || [];
          const hasFailed = steps.some((s) => s.status === 'failed');
          const curStep = steps.find((s) => s.status === 'running')
            || steps.find((s) => s.status === 'failed')
            || steps.find((s) => s.status === 'pending')
            || steps[steps.length - 1];
          const liveTask = curStep ? taskById.get(curStep.task_id) : null;
          const liveReceipt = liveTask?.receipt && typeof liveTask.receipt === 'object' ? liveTask.receipt : null;
          const receiptBits = [];
          if (liveReceipt) {
            if (liveReceipt.outcome !== 'ok' && liveReceipt.failure_kind && liveReceipt.failure_kind !== 'none') {
              const fkMap = {
                env: '环境故障',
                auth: '认证失效',
                sandbox: '沙箱受阻',
                code_verify: '代码门禁失败',
                merge_conflict: '基线冲突',
                timeout: '执行超时',
                stuck: '死循环',
              };
              receiptBits.push(`<span class="receipt-chip is-fail">${esc(fkMap[liveReceipt.failure_kind] || liveReceipt.failure_kind)}</span>`);
            }
            if (liveReceipt.branch_kept && liveReceipt.branch) {
              receiptBits.push(`<span class="receipt-chip is-warn">已保留分支 ${esc(liveReceipt.branch)}</span>`);
            }
            for (const g of (liveReceipt.gates || []).slice(0, 6)) {
              const cls = g.status === 'pass' ? 'is-ok' : g.status === 'skip' ? 'is-skip' : 'is-fail';
              const ic = g.status === 'pass' ? '✓' : g.status === 'skip' ? '⏭' : '✕';
              receiptBits.push(`<span class="receipt-chip ${cls}"${g.error ? ` title="${esc(g.error)}"` : ''}>${ic} ${esc(g.name)}</span>`);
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
          if (curStep?.role) liveBits.push(curStep.role);
          if (liveStage && liveStage !== '等待前序步骤') liveBits.push(liveStage);
          if (lastTail) liveBits.push(lastTail);
          const liveLine = ch.status === 'running'
            ? (liveBits.join(' · ') || `正在执行第 ${ch.current_step}/${ch.total_steps} 步…`)
            : '';
          const pct = ch.total_steps > 0 ? Math.round((ch.completed_steps / ch.total_steps) * 100) : 0;
          let badgeText = `推进中 ${ch.current_step}/${ch.total_steps}`;
          let cardCls = 'is-info';
          if (ch.status === 'pending_approval') {
            badgeText = '待确认启动';
            cardCls = 'is-warn';
          } else if (ch.status === 'paused') {
            badgeText = hasFailed ? `第 ${ch.current_step} 步失败` : `等待确认 · ${ch.completed_steps}/${ch.total_steps}`;
            cardCls = 'is-warn';
          }
          const pillsHtml = steps
            .map((s) => {
              const ic = CHAIN_STEP_ICON[s.status] || '○';
              const gateTag = s.gate === 'human' && s.status === 'pending' ? '·确认' : '';
              return `<span class="deck-chain-pill is-${esc(s.status)}" title="${esc(s.title)}">${ic} ${esc(s.step_order)}.${esc(s.title.slice(0, 14))}${gateTag}</span>`;
            })
            .join('');
          const btns = [];
          if (ch.status === 'pending_approval') {
            btns.push(`<button type="button" class="sm primary" data-deck-chain="${esc(ch.id)}" data-deck-chain-act="approve">批准并启动</button>`);
            btns.push(`<button type="button" class="sm danger" data-deck-chain="${esc(ch.id)}" data-deck-chain-act="cancel">取消计划</button>`);
          } else if (ch.status === 'paused') {
            if (hasFailed) {
              btns.push(`<button type="button" class="sm primary" data-deck-chain="${esc(ch.id)}" data-deck-chain-act="retry_step">重试本步</button>`);
            } else {
              btns.push(`<button type="button" class="sm primary" data-deck-chain="${esc(ch.id)}" data-deck-chain-act="resume">继续下一步</button>`);
            }
            btns.push(`<button type="button" class="sm" data-deck-chain="${esc(ch.id)}" data-deck-chain-act="skip_step">跳过本步</button>`);
            btns.push(`<button type="button" class="sm danger" data-deck-chain="${esc(ch.id)}" data-deck-chain-act="cancel">取消计划</button>`);
          } else if (ch.status === 'running') {
            btns.push(`<button type="button" class="sm" data-deck-chain="${esc(ch.id)}" data-deck-chain-act="pause">暂停推进</button>`);
            btns.push(`<button type="button" class="sm danger" data-deck-chain="${esc(ch.id)}" data-deck-chain-act="cancel">取消计划</button>`);
          }
          return `
            <div class="decision-card ${cardCls} deck-chain-card" data-decision-id="${esc(ch.id)}">
              <div class="decision-head">
                <span class="decision-title"><svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><use href="#ic-tasks"/></svg><span>${esc(ch.title)}</span></span>
                <span class="badge ${ch.status === 'running' ? '' : 'warn'}">${esc(badgeText)}</span>
              </div>
              <div class="chain-bar" aria-hidden="true"><span style="width:${pct}%"></span></div>
              ${ch.pause_reason && ch.status !== 'running' ? `<div class="decision-sub">${esc(ch.pause_reason)}</div>` : ''}
              ${receiptRowHtml}
              ${liveLine ? `<div class="deck-chain-live">${esc(liveLine.slice(0, 140))}</div>` : ''}
              <div class="deck-chain-pills">${pillsHtml}</div>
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

    actionDeckEl.querySelectorAll('[data-deck-chain-act]').forEach((b) => {
      b.onclick = async () => {
        const cid = b.dataset.deckChain;
        const action = b.dataset.deckChainAct;
        if (!cid || !action) return;
        playTap();
        b.disabled = true;
        try {
          await api(`/api/chains/${encodeURIComponent(cid)}/action`, {
            method: 'POST',
            body: { action },
          });
          const labels = {
            approve: '计划已批准并启动',
            resume: '已继续推进下一步',
            pause: '计划已暂停',
            retry_step: '已重新派发失败步骤',
            skip_step: '已跳过当前步骤',
            cancel: '计划已取消',
          };
          showToast(labels[action] || '计划已更新');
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
