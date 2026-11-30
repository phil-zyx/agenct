// Chat stream, typing indicator, dynamic work island, and floating pill composer coordinator.
import { api, esc, fmtTime, renderMarkdown, showToast } from './api.js';
import { playDone, playSend, playTap, playWarn } from './sound.js';
import { renderStepTrailHtml } from './triage.js';
import { bindHoldAction, closeContextMenu, initDelegatedCopy, openContextMenu, writeClipboard } from './ui.js';
import { createAttachmentsController } from './chat-attachments.js';
import { createActionDeckController } from './chat-deck.js';
import { createEngineController } from './chat-engine.js';
import {
  fmtCompactDuration,
  fmtDuration,
  humanizeStage,
  mergeById,
  randomId,
} from './chat-helpers.js';
import { createSuggestController } from './chat-suggest.js';

export function initChat({ state, onRefresh, onActivityChange }) {
  const scrollerEl = document.getElementById('scroller');
  const startersEl = document.getElementById('chat-starters');
  const listEl = document.getElementById('messages');
  const actionDeckEl = document.getElementById('chat-action-deck');
  const formEl = document.getElementById('chat-form');
  const pillEl = formEl.querySelector('.composer-pill');
  const orbitEl = document.getElementById('composer-orbit');
  const suggestEl = document.getElementById('composer-suggest');
  const statusThreadWrap = document.getElementById('status-thread-wrap');
  const statusThreadBtn = document.getElementById('status-thread-btn');
  const threadMenuEl = document.getElementById('composer-thread-menu');
  const statusSandboxChip = document.getElementById('status-sandbox-chip');
  const engineWrap = document.getElementById('composer-engine-wrap');
  const engineBtn = document.getElementById('composer-engine-btn');
  const engineLabel = document.getElementById('composer-engine-label');
  const engineMenu = document.getElementById('composer-engine-menu');
  const inputEl = document.getElementById('chat-input');
  const sendBtn = document.getElementById('send-btn');
  const fileEl = document.getElementById('file-input');
  const attsEl = document.getElementById('pending-atts');
  const stageEl = document.getElementById('stage-bar');
  const workIndicatorEl = document.getElementById('work-indicator');
  const workStageEl = document.getElementById('work-stage');
  const elapsedEl = document.getElementById('work-elapsed');
  const workStopBtn = document.getElementById('work-stop-btn');
  const workLogEl = document.getElementById('work-log');
  const logTailEl = document.getElementById('work-log-tail');
  const islandShellEl = document.getElementById('island-shell');
  const scrollBottomBtn = document.getElementById('scroll-bottom-btn');
  const headEl = document.getElementById('muse-head-toggle');
  const heroEl = document.getElementById('hero-avatar-wrap');
  const typingEl = document.getElementById('typing');
  const streamWrapEl = document.getElementById('stream-live');
  const streamMsgEl = document.getElementById('streaming-msg');
  const loadOlderWrap = document.getElementById('load-older-wrap');
  const loadOlderBtn = document.getElementById('load-older-btn');
  const threadFilterTitle = document.getElementById('thread-filter-title');
  const clearThreadFilterBtn = document.getElementById('clear-thread-filter');

  let lastFailed = null;
  let submitting = false;
  let activeTurn = null;
  const turnEvents = new Map();
  let optimisticMsg = null;
  let optimisticBaseLastId = 0;
  let streamingText = '';
  let streamRaf = 0;
  let olderMessages = [];
  let hasMoreGlobal = false;
  let activeThread = null;
  let threadMessages = [];
  let threadHasMore = false;
  let loadingOlder = false;
  let scrollAfterRender = true;
  let hasBootRendered = false;
  let lastSeenMsgId = 0;
  let switchingThread = false;
  let launchTimer = null;
  let brainWork = null;
  let taskWork = new Map();
  let visibleTaskId = null;
  let visibleWork = null;
  let elapsedTimer = null;
  let lastActivityKey = '';
  let lastTaskSnapshot = null;
  let currentStatusLabel = '';
  let donePulseTimer = null;
  let activeCancellableTaskId = null;
  let lastRenderedTail = '';
  const renderedContents = new Map();
  const renderedMsgs = new Map();

  function syncOrbitGeometry() {
    if (!pillEl || !orbitEl) return;
    const w = pillEl.clientWidth;
    const h = pillEl.clientHeight;
    if (!w || !h) return;
    const rawRx = parseFloat(getComputedStyle(pillEl).borderTopLeftRadius) || 26;
    const rx = Math.max(4, Math.min(rawRx - 0.75, Math.min(w, h) / 2 - 0.75));
    orbitEl.setAttribute('viewBox', `0 0 ${w} ${h}`);
    const rw = Math.max(0, w - 1.5);
    const rh = Math.max(0, h - 1.5);
    orbitEl.querySelectorAll('rect').forEach((rect) => {
      rect.setAttribute('x', '0.75');
      rect.setAttribute('y', '0.75');
      rect.setAttribute('width', String(rw));
      rect.setAttribute('height', String(rh));
      rect.setAttribute('rx', String(rx));
      rect.setAttribute('ry', String(rx));
    });
  }

  if (pillEl && typeof ResizeObserver === 'function') {
    const ro = new ResizeObserver(() => syncOrbitGeometry());
    ro.observe(pillEl);
  }

  if (workStopBtn) {
    bindHoldAction(
      workStopBtn,
      async () => {
        const tid = activeCancellableTaskId;
        if (!tid) return;
        try {
          await api(`/api/tasks/${encodeURIComponent(tid)}/action`, {
            method: 'POST',
            body: { action: 'cancel' },
          });
          showToast('任务已中止');
          await onRefresh();
        } catch (err) {
          showToast(err.message);
        }
      },
      { duration: 650, shortHint: '请长按「停止」确认中止任务' },
    );
  }

  const STARTER_CARDS = [
    {
      icon: '#ic-bolt',
      title: '巡检本机仓库',
      sub: '让在线节点查看工作区 git 状态与近期提交',
      prompt: '帮我检查在线本机节点的工作区仓库状态和最近几次提交。',
    },
    {
      icon: '#ic-shield',
      title: '配置我的军团角色',
      sub: '设定只读规划 planner 与可写执行 executor',
      prompt: '帮我配置两个军团角色：planner（只读规划）和 executor（可写执行）。',
    },
    {
      icon: '#ic-tasks',
      title: '创建每日定时汇报',
      sub: '每天固定时间自动汇总进展并推送到 IM',
      prompt: '帮我创建一个每天 18:30 的定时任务：汇总今天的代码提交与未完待办。',
    },
    {
      icon: '#ic-spark',
      title: '记住我的工作偏好',
      sub: '把习惯、环境事实或输出风格写入长期记忆',
      prompt: '记住：默认用中文简短汇报结论，涉及改动文件时先给计划再动手。',
    },
  ];

  function renderStartersOnce() {
    if (!startersEl || startersEl.dataset.ready) return;
    startersEl.dataset.ready = '1';
    startersEl.innerHTML = `
      <div class="starters-head">
        <h2 class="starters-heading">今天想推进什么工作？</h2>
        <p class="starters-lead">直接交代任务、派发执行节点，或从下面选一个常用起点</p>
      </div>
      <div class="starters-grid">
        ${STARTER_CARDS.map(
          (c, i) => `
          <button type="button" class="starter-card" data-starter-idx="${i}">
            <span class="starter-ic"><svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><use href="${esc(c.icon)}"/></svg></span>
            <span class="starter-body">
              <span class="starter-title">${esc(c.title)}</span>
              <span class="starter-sub">${esc(c.sub)}</span>
            </span>
          </button>`,
        ).join('')}
      </div>`;
    startersEl.querySelectorAll('[data-starter-idx]').forEach((btn) => {
      btn.onclick = () => {
        const card = STARTER_CARDS[Number(btn.dataset.starterIdx)];
        if (!card) return;
        playTap();
        inputEl.value = card.prompt;
        closeSuggest();
        syncComposerState();
        inputEl.focus();
        inputEl.setSelectionRange(inputEl.value.length, inputEl.value.length);
      };
    });
  }
  renderStartersOnce();

  function distFromBottom() {
    return Math.max(0, scrollerEl.scrollHeight - scrollerEl.scrollTop - scrollerEl.clientHeight);
  }

  function syncScrollBottom() {
    if (!scrollBottomBtn) return;
    const dist = distFromBottom();
    if (dist <= 60) {
      scrollBottomBtn.classList.remove('is-visible', 'has-unread');
    } else if (dist > 160) {
      scrollBottomBtn.classList.add('is-visible');
    }
  }

  scrollerEl?.addEventListener('scroll', syncScrollBottom, { passive: true });
  scrollBottomBtn?.addEventListener('click', () => {
    playTap();
    scrollBottomBtn.classList.remove('has-unread');
    scrollerEl.scrollTo({ top: scrollerEl.scrollHeight, behavior: 'smooth' });
  });

  function emitActivity() {
    if (!onActivityChange) return;
    const payload = {
      brainStage: typeof brainWork?.stage === 'string' ? brainWork.stage : '',
      streaming: Boolean(streamingText),
      taskStatus: typeof lastTaskSnapshot?.status === 'string' ? lastTaskSnapshot.status : '',
      taskStage: typeof lastTaskSnapshot?.stage === 'string' ? lastTaskSnapshot.stage : '',
      statusLabel: currentStatusLabel,
    };
    const key = `${payload.brainStage}|${payload.streaming ? 1 : 0}|${payload.taskStatus}|${payload.taskStage}|${payload.statusLabel}`;
    if (key === lastActivityKey) return;
    lastActivityKey = key;
    onActivityChange(payload);
  }

  function renderElapsed() {
    const secs = visibleWork ? Math.floor((performance.now() - visibleWork.startedAt) / 1000) : 0;
    elapsedEl.textContent = visibleWork ? fmtDuration(secs) : '';
    if (visibleWork) {
      const stage = typeof visibleWork.stage === 'string' ? visibleWork.stage.trim() : '';
      const shortStage = humanizeStage(stage, lastTaskSnapshot?.status);
      const nextLabel = `${shortStage} · ${fmtCompactDuration(secs)}`;
      if (nextLabel !== currentStatusLabel) {
        currentStatusLabel = nextLabel;
        emitActivity();
      }
    } else if (currentStatusLabel) {
      currentStatusLabel = '';
      emitActivity();
    }
  }

  function renderWork() {
    const tasks = [...taskWork.values()].map(({ work }) => work).filter(Boolean);
    const task = tasks.find((work) => work.status === 'running') || tasks[0];
    lastTaskSnapshot = task || null;
    visibleWork = brainWork || task;
    const busy = Boolean(visibleWork);
    const stage = typeof visibleWork?.stage === 'string' ? visibleWork.stage.trim() : '';
    const stageLower = stage.toLowerCase();
    let variant = 'stars';
    if (task?.status === 'queued') variant = 'spin';
    else if (task?.status === 'running') {
      variant = stageLower.includes('plan') || stageLower.includes('readonly') || stageLower.includes('只读')
        ? 'stars'
        : 'wave';
    } else if (streamingText || stageLower === 'summarizing') {
      variant = 'pulse';
    }
    if (workIndicatorEl) workIndicatorEl.dataset.thinkVariant = variant;

    const label = humanizeStage(stage, task?.status);
    const text = busy ? `正在工作 · ${label}` : '';
    if (workStageEl.textContent !== text) workStageEl.textContent = text;
    stageEl.classList.toggle('hide', !busy);
    headEl?.classList.toggle('is-thinking', busy);
    heroEl?.classList.toggle('is-thinking', busy);

    activeCancellableTaskId =
      task && (task.status === 'running' || task.status === 'queued') && task.taskId
        ? task.taskId
        : null;
    workStopBtn?.classList.toggle('hide', !activeCancellableTaskId);

    const taskId = visibleWork?.taskId;
    const rawTail = String(visibleWork?.logTail || '').trim();
    const tailLines = [];
    if (rawTail) {
      const splitLines = rawTail.includes('\n') ? rawTail.split(/\r?\n/) : rawTail.split(/\s+\|\s+/);
      for (const rawLine of splitLines) {
        const line = rawLine.trim();
        if (line && tailLines[tailLines.length - 1] !== line) tailLines.push(line);
      }
    }
    const tail = tailLines.join('\n');
    if (taskId !== visibleTaskId || !tail) workLogEl.open = false;
    visibleTaskId = taskId;
    if (tail !== lastRenderedTail) {
      lastRenderedTail = tail;
      logTailEl.innerHTML = tail ? renderStepTrailHtml(tailLines) : '';
    }
    workLogEl.dataset.steps = String(tailLines.length);
    workLogEl.classList.toggle('hide', !tail);

    renderElapsed();
    if (busy && elapsedTimer === null) elapsedTimer = setInterval(renderElapsed, 1000);
    if (!busy && elapsedTimer !== null) {
      clearInterval(elapsedTimer);
      elapsedTimer = null;
    }
    emitActivity();
  }

  function flashIslandDone() {
    if (!islandShellEl) return;
    islandShellEl.classList.remove('just-done');
    void islandShellEl.offsetWidth;
    islandShellEl.classList.add('just-done');
    clearTimeout(donePulseTimer);
    donePulseTimer = setTimeout(() => islandShellEl.classList.remove('just-done'), 1050);
  }

  function onTask(event, version) {
    const { task_id: taskId, status, stage, elapsed_secs: elapsed, log_tail: logTail } = event;
    if (typeof taskId !== 'string' || typeof status !== 'string') return;
    const previous = taskWork.get(taskId)?.work;
    const now = performance.now();
    const phase = status === 'running' && stage === undefined && event.node_id ? 'queued' : status;
    const active = phase === 'running' || phase === 'queued';
    const startedAt = Number.isFinite(elapsed) && elapsed >= 0
      ? now - elapsed * 1000
      : previous?.status === phase && stage !== 'Claimed by node' ? previous.startedAt : now;
    taskWork.set(taskId, {
      version,
      work: active ? { taskId, status: phase, startedAt, stage, logTail } : null,
    });
    renderWork();
  }

  function syncTasks(tasks, version) {
    const next = new Map();
    const myUid = state.user?.id;
    for (const task of tasks) {
      if (myUid && task.owner_id !== myUid) continue;
      if (task.status !== 'running') continue;
      const status = task.job_status || task.status;
      if (status !== 'running' && status !== 'queued') continue;
      const previous = taskWork.get(task.id)?.work;
      const sameRun = previous?.status === status
        && (previous.revision === undefined || previous.revision === task.revision);
      next.set(task.id, {
        version,
        work: {
          taskId: task.id, status, revision: task.revision,
          startedAt: sameRun ? previous.startedAt : performance.now(),
          stage: task.stage, logTail: status === 'running' ? task.log_tail : '',
        },
      });
    }
    // An event received during this request is newer than the snapshot may be.
    for (const [id, entry] of taskWork) {
      if (entry.version > version) next.set(id, entry);
    }
    taskWork = next;
    renderWork();
  }

  function clearStreaming() {
    if (streamRaf) {
      cancelAnimationFrame(streamRaf);
      streamRaf = 0;
    }
    const hadText = Boolean(streamingText);
    streamingText = '';
    if (streamWrapEl) streamWrapEl.classList.add('hide');
    if (streamMsgEl) streamMsgEl.innerHTML = '';
    if (hadText) emitActivity();
  }

  function flushStreamRender() {
    streamRaf = 0;
    if (!streamWrapEl || !streamMsgEl) return;
    if (!streamingText) {
      streamWrapEl.classList.add('hide');
      streamMsgEl.innerHTML = '';
      return;
    }
    typingEl.classList.add('hide');
    const nearBottom = distFromBottom() < 140;
    streamMsgEl.innerHTML = renderMarkdown(streamingText);
    streamWrapEl.classList.remove('hide');
    if (nearBottom) {
      scrollerEl.scrollTop = scrollerEl.scrollHeight;
    } else if (scrollBottomBtn) {
      scrollBottomBtn.classList.add('is-visible', 'has-unread');
    }
  }

  function syncComposerState() {
    if (!inputEl.value) {
      inputEl.style.height = '';
    } else {
      inputEl.style.height = 'auto';
      inputEl.style.height = `${Math.min(Math.max(inputEl.scrollHeight, 36), 180)}px`;
    }
    const active = inputEl.value.trim().length > 0 || attachments.hasPending();
    pillEl?.classList.toggle('has-content', active);
    syncOrbitGeometry();
  }


  const attachments = createAttachmentsController({
    pillEl,
    inputEl,
    fileEl,
    attsEl,
    syncComposerState,
  });
  const suggest = createSuggestController({
    state,
    inputEl,
    suggestEl,
    syncComposerState,
  });
  const { closeSuggest } = suggest;

  function clearActiveThread() {
    activeThread = null;
    threadMessages = [];
    threadHasMore = false;
    switchingThread = true;
    scrollAfterRender = true;
    render();
  }

  const { primaryNode, switchEngine, renderEnginePill, closeEngineMenu } = createEngineController({
    state,
    engineWrap,
    engineBtn,
    engineLabel,
    engineMenu,
    onRefresh,
  });
  const { closeThreadMenu, renderStatusTab, renderActionDeck } = createActionDeckController({
    state,
    actionDeckEl,
    statusThreadWrap,
    statusThreadBtn,
    threadMenuEl,
    statusSandboxChip,
    threadFilterTitle,
    clearThreadFilterBtn,
    getActiveThread: () => activeThread,
    clearActiveThread,
    setThreadFilter,
    primaryNode,
    onRefresh,
  });

  inputEl.addEventListener('keydown', (ev) => {
    if (suggest.handleKeydown(ev)) return;
    if (ev.key === 'Enter' && !ev.shiftKey && !ev.isComposing) {
      ev.preventDefault();
      formEl.requestSubmit();
    }
  });

  formEl.onsubmit = async (ev) => {
    ev.preventDefault();
    if (submitting || activeTurn) return;
    if (attachments.hasUploading()) {
      showToast('附件仍在上传，请稍候');
      return;
    }
    closeSuggest();
    let text = inputEl.value.trim();
    if (!text && !attachments.hasPending()) return;
    const refs = attachments.consumeMarkdownRefs();
    if (refs) {
      text = text ? `${text}\n\n${refs}` : refs;
    }
    submitting = true;
    sendBtn.disabled = true;
    playSend();
    clearTimeout(launchTimer);
    sendBtn.classList.remove('is-launching');
    void sendBtn.offsetWidth;
    sendBtn.classList.add('is-launching');
    launchTimer = setTimeout(() => sendBtn.classList.remove('is-launching'), 300);
    // Retrying the exact same text after a failure reuses its request_id, so the server
    // revives the failed message instead of storing a duplicate.
    const requestId =
      lastFailed && lastFailed.text === text ? lastFailed.requestId : `req-${randomId()}`;
    optimisticBaseLastId = (state.messages || []).reduce((max, m) => Math.max(max, m.id || 0), 0);
    optimisticMsg = {
      role: 'user',
      content: text,
      thread_id: activeThread ? activeThread.id : null,
      request_id: requestId,
      status: 'pending',
      created_at: Math.floor(Date.now() / 1000),
    };
    inputEl.value = '';
    syncComposerState();
    clearStreaming();
    render();
    typingEl.classList.remove('hide');
    const turnWork = { stage: 'connecting', startedAt: performance.now() };
    brainWork = turnWork;
    renderWork();
    scrollerEl.scrollTop = scrollerEl.scrollHeight;

    try {
      const chatBody = { message: text, request_id: requestId };
      if (activeThread) chatBody.thread_id = activeThread.id;
      const res = await api('/api/chat', {
        method: 'POST',
        body: chatBody,
      });
      submitting = false;
      if (res?.status === 'accepted') {
        activeTurn = { id: res.message_id || 0, requestId, text, work: turnWork };
        const syncedMsg = (state.messages || []).find(
          (m) =>
            m.role === 'user' &&
            ((res.message_id && m.id === res.message_id) ||
              (requestId && m.request_id === requestId)),
        );
        const terminalEv =
          (res.message_id && turnEvents.get(`id:${res.message_id}`)) ||
          (requestId && turnEvents.get(`req:${requestId}`));
        if (syncedMsg && syncedMsg.status !== 'pending') {
          syncTurnState();
        } else if (terminalEv) {
          await onRefresh().catch(() => syncTurnState());
        } else {
          syncTurnState();
        }
      } else {
        lastFailed = null;
        activeTurn = null;
        optimisticMsg = null;
        clearStreaming();
        sendBtn.disabled = false;
        typingEl.classList.add('hide');
        if (brainWork === turnWork) setStage('');
        await onRefresh();
        if (!document.activeElement || document.activeElement === document.body) {
          inputEl.focus();
        }
      }
    } catch (err) {
      submitting = false;
      optimisticMsg = null;
      clearStreaming();
      await onRefresh().catch(() => render());
      const serverMsg = (state.messages || []).find((m) => m.request_id === requestId);
      if (serverMsg?.status === 'complete') {
        lastFailed = null;
        activeTurn = null;
        sendBtn.disabled = false;
        typingEl.classList.add('hide');
        if (brainWork === turnWork) setStage('');
      } else if (
        serverMsg?.status === 'pending' ||
        (err.status === 409 && /already being processed/i.test(String(err.message || '')))
      ) {
        lastFailed = null;
        activeTurn = { id: serverMsg?.id || 0, requestId, text, work: turnWork };
        syncTurnState();
        showToast('连接波动，消息仍在后台处理，完成后会自动显示');
      } else {
        playWarn();
        activeTurn = null;
        sendBtn.disabled = false;
        typingEl.classList.add('hide');
        if (brainWork === turnWork) setStage('');
        lastFailed = { text, requestId };
        inputEl.value = text;
        syncComposerState();
        showToast(`发送失败：${err.message}`);
        inputEl.focus();
      }
    }
  };


  function currentMessages() {
    if (activeThread) {
      const liveThreadMsgs = (state.messages || []).filter((m) => m.thread_id === activeThread.id);
      return mergeById(threadMessages, liveThreadMsgs);
    }
    return mergeById(olderMessages, state.messages || []);
  }

  if (clearThreadFilterBtn) {
    clearThreadFilterBtn.onclick = (ev) => {
      ev.stopPropagation();
      closeThreadMenu();
      clearActiveThread();
    };
  }


  function clearThreadIfActive(threadId) {
    if (!activeThread || activeThread.id !== threadId) return;
    activeThread = null;
    threadMessages = [];
    threadHasMore = false;
    switchingThread = true;
    scrollAfterRender = true;
    render();
  }


  if (loadOlderBtn) {
    loadOlderBtn.onclick = async () => {
      if (loadingOlder) return;
      const list = currentMessages();
      const oldestId = list[0]?.id;
      if (!oldestId) return;
      loadingOlder = true;
      loadOlderBtn.disabled = true;
      const prevHeight = scrollerEl.scrollHeight;
      const prevTop = scrollerEl.scrollTop;
      try {
        const params = new URLSearchParams({ before_id: String(oldestId), limit: '40' });
        if (activeThread) params.set('thread_id', activeThread.id);
        const res = await api(`/api/messages?${params.toString()}`);
        const older = res?.messages || [];
        if (activeThread) {
          threadMessages = mergeById(older, threadMessages);
          threadHasMore = Boolean(res?.has_more);
        } else {
          olderMessages = mergeById(older, olderMessages);
          hasMoreGlobal = Boolean(res?.has_more);
        }
        scrollAfterRender = false;
        render();
        scrollerEl.scrollTop = prevTop + (scrollerEl.scrollHeight - prevHeight);
      } catch (err) {
        showToast(`加载历史消息失败：${err.message}`);
      } finally {
        loadingOlder = false;
        loadOlderBtn.disabled = false;
      }
    };
  }

  function render() {
    if (!activeThread && !olderMessages.length) {
      hasMoreGlobal = Boolean(state.has_more_messages);
    }
    if (activeThread) {
      const matched = (state.threads || []).find((t) => t.id === activeThread.id);
      if (matched) activeThread.title = matched.title;
    }
    renderStatusTab();
    renderActionDeck();
    listEl.dataset.filtered = activeThread ? 'true' : 'false';

    const showOlder = activeThread ? threadHasMore : hasMoreGlobal;
    if (loadOlderWrap) {
      loadOlderWrap.classList.toggle('hide', !showOlder);
    }

    const baseMsgs = currentMessages();
    let msgs = baseMsgs;
    if (optimisticMsg && (!activeThread || optimisticMsg.thread_id === activeThread.id)) {
      const synced = baseMsgs.some(
        (m) =>
          m.role === 'user' &&
          ((m.request_id && m.request_id === optimisticMsg.request_id) ||
            ((m.id || 0) > optimisticBaseLastId && m.content === optimisticMsg.content)),
      );
      if (!synced) {
        msgs = [...baseMsgs, optimisticMsg];
      }
    }
    if (startersEl) {
      const showStarters = !activeThread && msgs.length === 0 && !streamingText;
      startersEl.classList.toggle('hide', !showStarters);
    }
    if (!msgs.length) {
      renderedContents.clear();
      renderedMsgs.clear();
      listEl.innerHTML = '';
      scrollAfterRender = true;
      switchingThread = false;
      syncScrollBottom();
      syncTurnState();
      return;
    }
    const stickBottom = !hasBootRendered || switchingThread || Boolean(optimisticMsg) || distFromBottom() <= 160;
    const maxRenderedId = msgs.reduce((mx, m) => Math.max(mx, m.id || 0), 0);
    const animateNew = hasBootRendered && !switchingThread;
    let newAssistantArrived = false;
    renderedContents.clear();
    renderedMsgs.clear();
    listEl.innerHTML = msgs
      .map((m, idx) => {
        const key = String(idx);
        renderedContents.set(key, String(m.content || ''));
        renderedMsgs.set(key, m);
        const isNew = animateNew && (!m.id || m.id > lastSeenMsgId);
        if (isNew && !activeThread && m.role === 'assistant' && m.status !== 'failed') {
          newAssistantArrived = true;
        }
        const actionsHtml =
          m.role === 'assistant' && m.status !== 'failed'
            ? `<div class="msg-actions" aria-label="消息操作">
          <button type="button" class="msg-act-btn msg-act-copy" data-msg-idx="${key}" aria-label="复制全文" title="复制全文">
            <svg class="ic ic-copy" viewBox="0 0 24 24" aria-hidden="true"><use href="#ic-copy"/></svg>
            <svg class="ic ic-check" viewBox="0 0 24 24" aria-hidden="true"><use href="#ic-check"/></svg>
          </button>
          <button type="button" class="msg-act-btn msg-act-quote" data-msg-idx="${key}" aria-label="引用追问" title="引用追问">
            <svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><use href="#ic-reply"/></svg>
          </button>
        </div>`
            : '';
        return `
      <div class="msg msg-${esc(m.role)}${m.status === 'failed' ? ' msg-failed' : ''}${isNew ? ' msg-enter' : ''}" data-msg-idx="${key}">
        ${actionsHtml}
        <div>${renderMarkdown(m.content)}</div>
        <div class="msg-meta">${esc(fmtTime(m.created_at))}${
          m.status === 'failed'
            ? ' · 未送达，可重新发送'
            : m.role === 'user' && m.status === 'pending'
              ? ' · 处理中…'
              : ''
        }</div>
      </div>`;
      })
      .join('');
    if (!activeThread) {
      lastSeenMsgId = Math.max(lastSeenMsgId, maxRenderedId);
      hasBootRendered = true;
    }
    if (newAssistantArrived) playDone();
    switchingThread = false;
    if (scrollAfterRender && stickBottom) {
      scrollerEl.scrollTop = scrollerEl.scrollHeight;
      scrollBottomBtn?.classList.remove('has-unread');
    } else if (newAssistantArrived && !stickBottom && scrollBottomBtn) {
      scrollBottomBtn.classList.add('is-visible', 'has-unread');
    }
    syncScrollBottom();
    scrollAfterRender = true;
    syncTurnState();
  }

  function recordTurnEvent(key, value) {
    if (!key) return;
    if (turnEvents.has(key)) turnEvents.delete(key);
    turnEvents.set(key, value);
    while (turnEvents.size > 32) {
      const oldest = turnEvents.keys().next().value;
      turnEvents.delete(oldest);
    }
  }

  function onMessageEvent(ev) {
    if (!ev || (!ev.done && !ev.failed)) return;
    const entry = {
      status: ev.failed ? 'failed' : 'complete',
      error: typeof ev.error === 'string' ? ev.error : '',
    };
    if (ev.message_id) recordTurnEvent(`id:${ev.message_id}`, entry);
    if (ev.request_id) recordTurnEvent(`req:${ev.request_id}`, entry);
  }

  function syncTurnState() {
    const msgsAll = state.messages || [];
    const pendingMsg = [...msgsAll]
      .reverse()
      .find((m) => m.role === 'user' && m.status === 'pending');

    if (pendingMsg) {
      const sameTurn =
        activeTurn &&
        ((pendingMsg.id && activeTurn.id === pendingMsg.id) ||
          (pendingMsg.request_id && activeTurn.requestId === pendingMsg.request_id));
      const work = sameTurn
        ? activeTurn.work
        : brainWork || { stage: 'connecting', startedAt: performance.now() };
      activeTurn = {
        id: pendingMsg.id || 0,
        requestId: pendingMsg.request_id || '',
        text: pendingMsg.content || '',
        work,
      };
      if (!brainWork) {
        brainWork = work;
        renderWork();
      }
      sendBtn.disabled = true;
      if (!streamingText) typingEl.classList.remove('hide');
      return;
    }

    if (submitting) return;

    if (activeTurn) {
      const finished = activeTurn;
      const maxMsgId = msgsAll.reduce((mx, m) => Math.max(mx, m.id || 0), 0);
      const finishedMsg = [...msgsAll]
        .reverse()
        .find(
          (m) =>
            m.role === 'user' &&
            ((finished.id && m.id === finished.id) ||
              (finished.requestId && m.request_id === finished.requestId)),
        );
      const terminalEv =
        (finished.id && turnEvents.get(`id:${finished.id}`)) ||
        (finished.requestId && turnEvents.get(`req:${finished.requestId}`));
      const settled =
        Boolean(finishedMsg && finishedMsg.status !== 'pending') ||
        Boolean(terminalEv) ||
        (finished.id && maxMsgId >= finished.id);
      if (!settled) {
        sendBtn.disabled = true;
        if (!streamingText) typingEl.classList.remove('hide');
        return;
      }

      activeTurn = null;
      optimisticMsg = null;
      clearStreaming();
      typingEl.classList.add('hide');
      sendBtn.disabled = false;
      if (brainWork) setStage('');

      if (finishedMsg?.status === 'failed' || terminalEv?.status === 'failed') {
        const errText = terminalEv?.error || '';
        const textToRetry = finishedMsg?.content || finished.text || '';
        const retryReqId = finishedMsg?.request_id || finished.requestId || '';
        playWarn();
        if (textToRetry && retryReqId) {
          lastFailed = { text: textToRetry, requestId: retryReqId };
          if (!inputEl.value.trim()) {
            inputEl.value = textToRetry;
            syncComposerState();
          }
        }
        showToast(errText ? `发送失败：${errText}` : '消息处理失败，可重新发送');
      } else {
        lastFailed = null;
        const activeTag = document.activeElement?.tagName;
        if (!activeTag || activeTag === 'BODY') {
          inputEl.focus();
        }
      }
      return;
    }

    sendBtn.disabled = false;
    typingEl.classList.add('hide');
  }

  async function setThreadFilter(threadId, title) {
    if (!threadId) return;
    activeThread = { id: threadId, title: title || threadId };
    threadMessages = [];
    threadHasMore = false;
    switchingThread = true;
    try {
      const params = new URLSearchParams({ thread_id: threadId, limit: '40' });
      const res = await api(`/api/messages?${params.toString()}`);
      threadMessages = res?.messages || [];
      threadHasMore = Boolean(res?.has_more);
      scrollAfterRender = true;
      render();
    } catch (err) {
      switchingThread = false;
      showToast(`加载线程记录失败：${err.message}`);
    }
  }

  function setStage(stage) {
    if (stage) {
      brainWork ??= { startedAt: performance.now() };
      brainWork.stage = stage;
    } else {
      brainWork = null;
    }
    renderWork();
  }

  function onDelta(delta) {
    if (!delta) return;
    if (delta.done || delta.reset) {
      clearStreaming();
      return;
    }
    if (typeof delta.text === 'string' && delta.text) {
      const wasEmpty = !streamingText;
      streamingText += delta.text;
      if (wasEmpty) {
        startersEl?.classList.add('hide');
        emitActivity();
        renderWork();
      }
      if (!streamRaf) {
        streamRaf = requestAnimationFrame(flushStreamRender);
      }
    }
  }

  function insertMention(username) {
    const prefix = `@${username} `;
    if (!inputEl.value.startsWith(prefix)) {
      inputEl.value = prefix + inputEl.value;
    }
    syncComposerState();
    inputEl.focus();
  }


  document.addEventListener('click', (ev) => {
    if (engineWrap && !engineWrap.contains(ev.target)) closeEngineMenu();
    if (statusThreadWrap && !statusThreadWrap.contains(ev.target)) closeThreadMenu();
    if (formEl && !formEl.contains(ev.target)) closeSuggest();
  });
  document.addEventListener('keydown', (ev) => {
    if (ev.key === 'Escape') {
      closeEngineMenu();
      closeThreadMenu();
      closeSuggest();
      closeContextMenu();
    }
  });

  listEl?.addEventListener('contextmenu', (ev) => {
    if (window.getSelection()?.toString()?.trim()) return;
    const msgEl = ev.target?.closest?.('.msg[data-msg-idx]');
    if (!msgEl) return;
    const idx = msgEl.dataset.msgIdx || '';
    const raw = renderedContents.get(idx) || '';
    const meta = renderedMsgs.get(idx);
    if (!raw) return;
    ev.preventDefault();
    const codeMatch = raw.match(/```[^\n]*\n([\s\S]*?)```/);
    const items = [
      {
        label: '复制全文',
        icon: '#ic-copy',
        onSelect: async () => {
          const ok = await writeClipboard(raw);
          showToast(ok ? '已复制消息全文' : '复制失败，请手动选择');
        },
      },
      {
        label: '引用追问',
        icon: '#ic-reply',
        onSelect: () => {
          const snippet = raw
            .split(/\r?\n/)
            .map((l) => l.replace(/^#+\s*/, '').trim())
            .filter(Boolean)
            .slice(0, 2)
            .join(' ')
            .slice(0, 110);
          if (!snippet) return;
          const prefix = `> ${snippet}\n\n`;
          inputEl.value = inputEl.value.trim() ? `${prefix}${inputEl.value}` : prefix;
          syncComposerState();
          inputEl.focus();
          inputEl.setSelectionRange(inputEl.value.length, inputEl.value.length);
        },
      },
    ];
    if (codeMatch?.[1]) {
      items.push({
        label: '复制代码块',
        icon: '#ic-file',
        onSelect: async () => {
          const ok = await writeClipboard(codeMatch[1].trim());
          showToast(ok ? '已复制代码块' : '复制失败');
        },
      });
    }
    if (meta?.thread_id && !activeThread) {
      const thrTitle =
        (state.threads || []).find((t) => t.id === meta.thread_id)?.title || meta.thread_id;
      items.push({ separator: true });
      items.push({
        label: `只看话题「${thrTitle.slice(0, 14)}」`,
        icon: '#ic-tasks',
        onSelect: () => setThreadFilter(meta.thread_id, thrTitle),
      });
    }
    openContextMenu({ x: ev.clientX, y: ev.clientY, items });
  });

  listEl?.addEventListener('click', async (ev) => {
    const copyBtn = ev.target?.closest?.('.msg-act-copy');
    if (copyBtn) {
      ev.preventDefault();
      ev.stopPropagation();
      const raw = renderedContents.get(copyBtn.dataset.msgIdx || '') || '';
      if (!raw) return;
      const ok = await writeClipboard(raw);
      if (!ok) {
        playWarn();
        showToast('复制失败，请手动选择复制');
        return;
      }
      playTap();
      copyBtn.classList.add('is-copied');
      clearTimeout(copyBtn._copyTimer);
      copyBtn._copyTimer = setTimeout(() => copyBtn.classList.remove('is-copied'), 1600);
      return;
    }
    const quoteBtn = ev.target?.closest?.('.msg-act-quote');
    if (quoteBtn) {
      ev.preventDefault();
      ev.stopPropagation();
      const raw = renderedContents.get(quoteBtn.dataset.msgIdx || '') || '';
      const snippet = raw
        .split(/\r?\n/)
        .map((l) => l.replace(/^#+\s*/, '').trim())
        .filter(Boolean)
        .slice(0, 2)
        .join(' ')
        .slice(0, 110);
      if (!snippet) return;
      playTap();
      const prefix = `> ${snippet}\n\n`;
      inputEl.value = inputEl.value.trim() ? `${prefix}${inputEl.value}` : prefix;
      syncComposerState();
      inputEl.focus();
      inputEl.setSelectionRange(inputEl.value.length, inputEl.value.length);
    }
  });

  document.addEventListener('visibilitychange', () => {
    if (!document.hidden && activeTurn) {
      onRefresh().catch(() => {});
    }
  });

  initDelegatedCopy(listEl);
  syncComposerState();
  renderEnginePill();
  renderStatusTab();
  return { render, setStage, onDelta, onTask, onMessageEvent, syncTasks, insertMention, setThreadFilter, clearThreadIfActive, renderEnginePill, flashIslandDone, switchEngine };
}
