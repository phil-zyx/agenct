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

    const actionable = [];
    for (const t of tasks) {
      const isElevPending = t.requester_id === uid && t.status === 'pending' && t.sandbox === 'elevated';
      const isBlockedFail = t.requester_id === uid && t.status === 'failed' && Boolean(t.blocked_reason);
      const isCollab = t.requester_id !== uid && (t.status === 'pending' || t.status === 'running');
      if (isElevPending || isBlockedFail) {
        actionable.push({ kind: 'elev', task: t });
      } else if (isCollab) {
        actionable.push({ kind: 'collab', task: t });
      }
      if (actionable.length >= 3) break;
    }

    if (!actionable.length) {
      actionDeckEl.classList.add('hide');
      actionDeckEl.innerHTML = '';
      return;
    }

    actionDeckEl.innerHTML = actionable
      .map(({ kind, task: t }) => {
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
