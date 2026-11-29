// Settings pane: model/auth config, automation permissions, nodes, GitLab, and IM channels.
import { api, esc, showToast } from './api.js';
import { playTap, playToggle } from './sound.js';
import { COPY_BTN_HTML, bindHoldAction } from './ui.js';
import { bindNodeHandlers, nodesCardHtml } from './drawer-helpers.js';

export function createSettingsPane({
  state,
  ctx,
  settingsBody,
  settingsTabsEl,
  onRefresh,
  loadIntegrations,
}) {
  let activeSettingsTab = 'model-auth';

  function syncSettingsTabs() {
    settingsTabsEl?.querySelectorAll('[data-settings-tab]').forEach((btn) => {
      const on = btn.dataset.settingsTab === activeSettingsTab;
      btn.classList.toggle('on', on);
      btn.setAttribute('aria-selected', String(on));
    });
    settingsBody?.querySelectorAll('[data-settings-panel]').forEach((panel) => {
      panel.classList.toggle('hide', panel.dataset.settingsPanel !== activeSettingsTab);
    });
  }

  settingsTabsEl?.addEventListener('click', (ev) => {
    const btn = ev.target?.closest?.('[data-settings-tab]');
    if (!btn) return;
    const next = btn.dataset.settingsTab;
    if (!next || next === activeSettingsTab) return;
    activeSettingsTab = next;
    playTap();
    syncSettingsTabs();
  });

  function renderSettingsSkeleton() {
    if (!settingsBody) return;
    settingsBody.innerHTML = `
      <section class="panel-card skel-card" aria-busy="true">
        <div class="skel-bar skel-title"></div>
        <div class="skel-bar skel-line"></div>
        <div class="skel-bar skel-field"></div>
        <div class="skel-bar skel-field"></div>
      </section>
      <section class="panel-card skel-card" aria-busy="true">
        <div class="skel-bar skel-title"></div>
        <div class="skel-bar skel-line"></div>
        <div class="skel-bar skel-line short"></div>
      </section>`;
  }

  async function openSettings(tab) {
    if (tab) activeSettingsTab = tab;
    syncSettingsTabs();
    if (!ctx.integrationsLoaded) {
      renderSettingsSkeleton();
      await loadIntegrations();
      renderSettingsPane();
      return;
    }
    renderSettingsPane();
    loadIntegrations().then(() => {
      const settingsView = document.getElementById('settings-view');
      const active = document.activeElement;
      const editing = active && settingsView?.contains(active) && ['INPUT', 'TEXTAREA', 'SELECT'].includes(active.tagName);
      if (!editing && settingsView && !settingsView.classList.contains('hide')) {
        renderSettingsPane();
      }
    });
  }

  function renderSettingsPane() {
    const perms = state.permissions || {};
    const gl = ctx.integrations.gitlab || {};
    const im = ctx.integrations.im || {};
    const models = ctx.integrations.models || {};
    const def = models.server_default || {};
    const nodes = state.nodes || [];
    const modelFields = (slot, ep, placeholderModel) => `
          <label class="field-label">接口地址（OpenAI 兼容，以 /chat/completions 结尾）</label>
          <input type="url" name="${slot}_url" value="${esc(ep?.url || '')}" placeholder="https://api.deepseek.com/v1/chat/completions">
          <label class="field-label">模型名</label>
          <input type="text" name="${slot}_model" value="${esc(ep?.model || '')}" placeholder="${esc(placeholderModel)}">
          <label class="field-label">API Key ${ep?.key_preview ? `(已保存 ${esc(ep.key_preview)})` : '(未配置)'}</label>
          <input type="password" name="${slot}_key" placeholder="${ep ? '留空保持不变' : 'sk-...'}" autocomplete="off">`;

    settingsBody.innerHTML = `
      <div class="settings-panel${activeSettingsTab === 'model-auth' ? '' : ' hide'}" data-settings-panel="model-auth">
      ${
        models.secrets_encrypted === false
          ? '<div class="sandbox-block-note mb-10">安全提示：服务器尚未配置 AGENCT_MASTER_KEY，用户自定义 API Key、GitLab PAT 与 IM Webhook 当前以明文存储在 SQLite 中。生产部署建议设置 AGENCT_MASTER_KEY 并运行 agenct-hub reencrypt-secrets。</div>'
          : ''
      }
      <section class="panel-card">
        <h3>大脑模型</h3>
        <p class="note">不配置则使用服务器默认：${esc(def.brain_model || '-')}${def.brain_supports_images ? '（支持图片）' : '（仅文字）'}${def.vision_model ? `，识图：${esc(def.vision_model)}` : ''}</p>
        <form id="models-form">
          ${modelFields('brain', models.brain, 'deepseek-chat / gpt-4o / qwen-vl-max')}
          <label class="toggle"><span>该模型支持图片输入（直接看图）</span><input type="checkbox" name="brain_images" ${models.brain?.supports_images ? 'checked' : ''}></label>
          <details class="mt-6" ${models.vision ? 'open' : ''}>
            <summary>识图模型（可选：大脑不能看图时，先把图片转成文字）</summary>
            ${modelFields('vision', models.vision, 'qwen-vl-plus / glm-4v-flash / gpt-4o-mini')}
          </details>
          <div class="row">
            <button type="submit" class="primary sm">保存</button>
            <button type="button" id="models-test-btn" class="sm">测试连通</button>
            ${models.brain ? '<button type="button" id="models-clear-brain" class="sm danger">恢复默认大脑</button>' : ''}
            ${models.vision ? '<button type="button" id="models-clear-vision" class="sm danger">移除识图模型</button>' : ''}
          </div>
        </form>
      </section>

      <section class="panel-card">
        <h3>自动化授权（默认全部关闭）</h3>
        <form id="perms-form">
          <label class="toggle"><span>自动接手同事协作并派发节点</span><input type="checkbox" name="auto_accept" ${perms.auto_accept ? 'checked' : ''}></label>
          <label class="toggle"><span>节点完成后自动交付给同事</span><input type="checkbox" name="auto_deliver" ${perms.auto_deliver ? 'checked' : ''}></label>
          <label class="toggle"><span>GitLab @提及后自动派发节点执行</span><input type="checkbox" name="gitlab_execute" ${perms.gitlab_execute ? 'checked' : ''}></label>
          <label class="toggle"><span>GitLab 执行结果自动评论回写</span><input type="checkbox" name="gitlab_reply" ${perms.gitlab_reply ? 'checked' : ''}></label>
          <div class="row"><button type="submit" class="primary sm">保存授权</button></div>
        </form>
      </section>
      </div>

      <div class="settings-panel${activeSettingsTab === 'nodes' ? '' : ' hide'}" data-settings-panel="nodes">
      ${nodesCardHtml(nodes, { lastInstallCmd: ctx.lastInstallCmd })}
      </div>

      <div class="settings-panel${activeSettingsTab === 'channels' ? '' : ' hide'}" data-settings-panel="channels">
      <section class="panel-card">
        <h3>GitLab 接入</h3>
        <form id="gl-form">
          <label class="field-label">GitLab 实例（受服务器白名单限制）</label>
          <input type="url" name="base_url" value="${esc(gl.base_url || '')}">
          <label class="field-label">Personal Access Token ${gl.configured ? `(已保存 ${esc(gl.token_preview)})` : '(未配置)'}</label>
          <input type="password" name="token" placeholder="留空保持不变">
          <label class="toggle"><span>定时轮询 GitLab Todo</span><input type="checkbox" name="auto_poll_todos" ${gl.auto_poll_todos ? 'checked' : ''}></label>
          <div class="row"><button type="submit" class="primary sm">保存 GitLab 配置</button></div>
        </form>
      </section>

      <section class="panel-card">
        <h3>IM 随身双向接入（免公网端口）</h3>
        <p class="note">支持团队共享同一企微/钉钉机器人：每位成员用自己账号生成口令并给机器人发送 <code>/bind 口令</code>，发言时按成员身份自动路由到各自的 Agenct 空间、记忆与节点。</p>
        ${(() => {
          const wecom = im.wecom || {};
          const dd = im.dingtalk || {};
          const sharedWecom = Boolean(im.shared_wecom_online);
          const sharedDd = Boolean(im.shared_dingtalk_online);
          const hasOwnCreds = Boolean(wecom.configured || dd.configured);
          const showCredsOpen = hasOwnCreds || Boolean(state.user?.is_admin) || (!sharedWecom && !sharedDd);
          const statusBadge = (st, enabled, shared) => {
            if (enabled) {
              const s = st?.state || 'connecting';
              if (s === 'connected') return '<span class="badge ok">长连接在线</span>';
              if (s === 'error') return '<span class="badge">连接异常</span>';
              return '<span class="badge warn">连接中</span>';
            }
            return shared ? '<span class="badge ok">团队机器人在线</span>' : '<span class="badge">未接入</span>';
          };
          const bindNotice = ctx.lastImBindCode
            ? `<div class="sandbox-block-note mb-10">
                 <div>请用你的企业微信或钉钉（单聊或群聊 <code>@机器人</code>）发送下方配对口令（15 分钟内有效）：</div>
                 <div class="install-box mt-6"><code>/bind ${esc(ctx.lastImBindCode)}</code>${COPY_BTN_HTML}</div>
               </div>`
            : im.bind_pending
              ? '<div class="sandbox-block-note mb-10">已有生效中的配对口令待验证；若忘记可点击下方「重新生成口令」。</div>'
              : '';
          const credsInner = `
              <div class="item">
                <div class="item-head">
                  <strong>企业微信 · 智能机器人（API 长连接）</strong>
                  <div class="row mt-0">${statusBadge(wecom.status, wecom.enabled, sharedWecom)}</div>
                </div>
                ${wecom.status?.state === 'error' && wecom.status?.last_error ? `<p class="note cron-failed">${esc(wecom.status.last_error)}</p>` : ''}
                <label class="toggle"><span>启用企业微信长连接</span><input type="checkbox" name="wecom_enabled" ${wecom.enabled ? 'checked' : ''}></label>
                <label class="field-label">Bot ID</label>
                <input type="text" name="wecom_bot_id" value="${esc(wecom.bot_id || '')}" placeholder="工作台 → 智能机器人 → API 长连接 → Bot ID">
                <label class="field-label">Secret ${wecom.configured ? `(已保存 ${esc(wecom.secret_preview)})` : '(未配置)'}</label>
                <input type="password" name="wecom_secret" placeholder="${wecom.configured ? '留空保持不变' : '机器人 Secret'}" autocomplete="off">
              </div>

              <div class="item">
                <div class="item-head">
                  <strong>钉钉 · 企业内部机器人（Stream 模式）</strong>
                  <div class="row mt-0">${statusBadge(dd.status, dd.enabled, sharedDd)}</div>
                </div>
                ${dd.status?.state === 'error' && dd.status?.last_error ? `<p class="note cron-failed">${esc(dd.status.last_error)}</p>` : ''}
                <label class="toggle"><span>启用钉钉 Stream 长连接</span><input type="checkbox" name="dingtalk_enabled" ${dd.enabled ? 'checked' : ''}></label>
                <label class="field-label">Client ID（AppKey）</label>
                <input type="text" name="dingtalk_client_id" value="${esc(dd.client_id || '')}" placeholder="钉钉开放平台 → 企业内部应用 → AppKey">
                <label class="field-label">Client Secret（AppSecret）${dd.configured ? `(已保存 ${esc(dd.secret_preview)})` : '(未配置)'}</label>
                <input type="password" name="dingtalk_client_secret" placeholder="${dd.configured ? '留空保持不变' : 'AppSecret'}" autocomplete="off">
              </div>`;
          return `
            <div class="item mb-10">
              <div class="item-head">
                <strong>我的账号配对状态</strong>
                <div class="row mt-0">
                  ${wecom.bound_user_id ? `<span class="badge ok">企微 ${esc(wecom.bound_user_id)}</span>` : `<span class="badge ${sharedWecom ? 'warn' : ''}">${sharedWecom ? '企微待配对' : '企微未绑定'}</span>`}
                  ${dd.bound_staff_id ? `<span class="badge ok">钉钉 ${esc(dd.bound_staff_id)}</span>` : `<span class="badge ${sharedDd ? 'warn' : ''}">${sharedDd ? '钉钉待配对' : '钉钉未绑定'}</span>`}
                </div>
              </div>
              <div class="row">
                <button type="button" id="im-bind-btn" class="primary sm">${im.bind_pending ? '重新生成口令' : '生成配对口令'}</button>
                <button type="button" id="im-test-btn" class="sm">发送测试</button>
                ${wecom.bound_user_id ? '<button type="button" id="im-unbind-wecom" class="sm danger">解绑企微</button>' : ''}
                ${dd.bound_staff_id ? '<button type="button" id="im-unbind-dd" class="sm danger">解绑钉钉</button>' : ''}
              </div>
            </div>
            ${bindNotice}
            <form id="im-form">
              ${
                showCredsOpen
                  ? credsInner
                  : `<details class="mt-6"><summary>机器人连接凭证（管理员已接入团队机器人，成员无需填写，直接上方生成口令配对即可）</summary>${credsInner}</details>`
              }

              <details class="mt-6" ${im.configured ? 'open' : ''}>
                <summary>可选：群自定义机器人单向通知 Webhook</summary>
                <label class="field-label">平台</label>
                <select name="provider">
                  ${['wecom', 'dingtalk', 'feishu'].map((k) => `<option value="${k}" ${(im.provider || 'wecom') === k ? 'selected' : ''}>${k}</option>`).join('')}
                </select>
                <label class="field-label">Webhook URL ${im.configured ? '(已配置)' : '(未配置)'}</label>
                <input type="url" name="webhook_url" placeholder="${im.configured ? '留空保持不变' : 'https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=...'}">
                <label class="field-label">加签密钥（可选，钉钉/飞书群机器人）${im.webhook_secret_configured ? '(已保存)' : ''}</label>
                <input type="password" name="webhook_secret" placeholder="${im.webhook_secret_configured ? '留空保持不变' : 'SEC...'}" autocomplete="off">
                ${im.configured ? '<div class="row"><button type="button" id="im-clear-webhook" class="sm danger">清除群 Webhook</button></div>' : ''}
              </details>

              <label class="toggle mt-6"><span>收到同事协作请求时通知</span><input type="checkbox" name="notify_delegation" ${im.notify_delegation !== false ? 'checked' : ''}></label>
              <label class="toggle"><span>任务完成、单次放行或定时汇报时通知</span><input type="checkbox" name="notify_delivery" ${im.notify_delivery !== false ? 'checked' : ''}></label>

              <div class="row">
                <button type="submit" class="primary sm">保存配置</button>
              </div>
            </form>`;
        })()}
      </section>
      </div>`;

    syncSettingsTabs();
    bindNodeHandlers(settingsBody, { onRefresh, setLastInstallCmd: (cmd) => { ctx.lastInstallCmd = cmd; } });
    settingsBody.querySelectorAll('label.toggle input[type="checkbox"]').forEach((cb) => {
      cb.addEventListener('change', () => playToggle(cb.checked));
    });
    const saveModels = async (body, okMsg) => {
      try {
        ctx.integrations.models = await api('/api/settings/models', { method: 'PUT', body });
        showToast(okMsg);
        renderSettingsPane();
      } catch (err) {
        showToast(err.message);
      }
    };
    document.getElementById('models-form').onsubmit = async (ev) => {
      ev.preventDefault();
      const f = ev.target;
      const slot = (name, extra = {}) => {
        const url = f[`${name}_url`].value.trim();
        const model = f[`${name}_model`].value.trim();
        if (!url && !model) return undefined;
        return { url, model, api_key: f[`${name}_key`].value.trim() || null, ...extra };
      };
      const body = {};
      const brain = slot('brain', { supports_images: f.brain_images.checked });
      const vision = slot('vision');
      if (brain) body.brain = brain;
      if (vision) body.vision = vision;
      if (!brain && !vision) {
        showToast('请填写接口地址和模型名');
        return;
      }
      await saveModels(body, '模型配置已保存');
    };
    const clearBrainBtn = document.getElementById('models-clear-brain');
    bindHoldAction(clearBrainBtn, () => saveModels({ clear_brain: true }, '已恢复默认大脑模型'), {
      shortHint: '请长按「恢复默认大脑」确认清除',
    });
    const clearVisionBtn = document.getElementById('models-clear-vision');
    bindHoldAction(clearVisionBtn, () => saveModels({ clear_vision: true }, '已移除识图模型'), {
      shortHint: '请长按「移除识图模型」确认删除',
    });
    document.getElementById('models-test-btn').onclick = async () => {
      try {
        const r = await api('/api/settings/models/test', { method: 'POST' });
        const fmt = (label, x) =>
          x ? `${label} ${x.model}：${x.ok ? '连通 ✓' : `失败（${x.error}）`}` : '';
        showToast([fmt('大脑', r.brain), fmt('识图', r.vision)].filter(Boolean).join('；'));
      } catch (err) {
        showToast(err.message);
      }
    };
    document.getElementById('perms-form').onsubmit = async (ev) => {
      ev.preventDefault();
      const f = ev.target;
      await api('/api/automation/permissions', {
        method: 'PUT',
        body: {
          auto_accept: f.auto_accept.checked,
          auto_deliver: f.auto_deliver.checked,
          gitlab_execute: f.gitlab_execute.checked,
          gitlab_reply: f.gitlab_reply.checked,
        },
      });
      showToast('自动化授权已更新');
      await onRefresh();
    };
    document.getElementById('gl-form').onsubmit = async (ev) => {
      ev.preventDefault();
      const f = ev.target;
      try {
        await api('/api/integrations/gitlab', {
          method: 'PUT',
          body: {
            base_url: f.base_url.value.trim(),
            token: f.token.value.trim() || null,
            auto_poll_todos: f.auto_poll_todos.checked,
          },
        });
        showToast('GitLab 配置已保存');
        await loadIntegrations();
        renderSettingsPane();
      } catch (err) {
        showToast(err.message);
      }
    };
    const saveImPayload = async (body, okMsg) => {
      try {
        const res = await api('/api/integrations/im', { method: 'PUT', body });
        if (res.bind_code) {
          ctx.lastImBindCode = res.bind_code;
          showToast(`已生成配对口令：/bind ${res.bind_code}`);
        } else {
          showToast(okMsg);
        }
        await loadIntegrations();
        renderSettingsPane();
      } catch (err) {
        showToast(err.message);
      }
    };
    document.getElementById('im-form').onsubmit = async (ev) => {
      ev.preventDefault();
      const f = ev.target;
      const body = {
        wecom: {
          enabled: f.wecom_enabled.checked,
          bot_id: f.wecom_bot_id.value.trim(),
          secret: f.wecom_secret.value.trim() || null,
        },
        dingtalk: {
          enabled: f.dingtalk_enabled.checked,
          client_id: f.dingtalk_client_id.value.trim(),
          client_secret: f.dingtalk_client_secret.value.trim() || null,
        },
        provider: f.provider.value,
        webhook_url: f.webhook_url.value.trim() || null,
        webhook_secret: f.webhook_secret.value.trim() || null,
        notify_delegation: f.notify_delegation.checked,
        notify_delivery: f.notify_delivery.checked,
      };
      await saveImPayload(body, 'IM 配置已保存');
    };
    document.getElementById('im-bind-btn').onclick = async () => {
      await saveImPayload({ issue_bind_code: true }, '已生成配对口令');
    };
    document.getElementById('im-unbind-wecom')?.addEventListener('click', async () => {
      await saveImPayload({ wecom: { clear_bind: true }, issue_bind_code: true }, '已解绑企微账号');
    });
    document.getElementById('im-unbind-dd')?.addEventListener('click', async () => {
      await saveImPayload({ dingtalk: { clear_bind: true }, issue_bind_code: true }, '已解绑钉钉账号');
    });
    document.getElementById('im-clear-webhook')?.addEventListener('click', async () => {
      await saveImPayload({ clear_webhook: true, clear_webhook_secret: true }, '已清除群 Webhook');
    });
    document.getElementById('im-test-btn').onclick = async () => {
      try {
        const res = await api('/api/integrations/im/test', { method: 'POST' });
        const channels = (res.delivered || []).join('、');
        showToast(channels ? `测试消息已发送（${channels}）` : '测试消息已发送');
      } catch (err) {
        showToast(err.message);
      }
    };
  }


  return { openSettings, renderSettingsPane };
}
