// Unit & XSS regression tests for extracted native ESM drawer/chat helper modules.
import assert from 'node:assert/strict';
import test from 'node:test';

import {
  compactTextHtml,
  engineCheckboxesHtml,
  engineSelectOptions,
  formatStage,
  parseCapabilities,
  rolesCardHtml,
  stripMdHeading,
} from '../hub/web/js/drawer-helpers.js';
import {
  attachmentBadgeLabel,
  buildSuggestCandidates,
  engineScopeLabel,
  fmtCompactDuration,
  fmtDuration,
  humanizeStage,
  mergeById,
  nodeIsolationSummary,
  parseNodeCaps,
} from '../hub/web/js/chat-helpers.js';

test('drawer-helpers: parseCapabilities & formatStage & stripMdHeading', () => {
  const caps = parseCapabilities('os:linux|repos:agenct,docs|sandbox:readonly|isolation:bwrap|elevated:1|codex_net:1');
  assert.equal(caps.summary, 'Linux · 2 个仓库');
  assert.deepEqual(caps.repos, ['agenct', 'docs']);
  assert.equal(caps.sandbox, 'readonly');
  assert.equal(caps.isolation, 'bwrap');
  assert.equal(caps.elevated, true);
  assert.equal(caps.codexNet, true);

  assert.equal(formatStage('done'), '');
  assert.equal(formatStage('Claimed by node'), '节点已接单');
  assert.equal(formatStage('Running codex'), 'codex 执行中');

  assert.equal(stripMdHeading('# SOUL.md\n简洁直接'), '简洁直接');
  assert.equal(stripMdHeading('# MEMORY.md - 长期记忆\n- 偏好中文'), '- 偏好中文');
});

test('drawer-helpers: HTML builders escape untrusted text safely', () => {
  const html = compactTextHtml('<script>alert(1)</script>', 60);
  assert.ok(!html.includes('<script>'), html);
  assert.ok(html.includes('&lt;script&gt;'), html);

  const opts = engineSelectOptions('codex');
  assert.ok(opts.includes('<option value="codex" selected>codex</option>'), opts);

  const checks = engineCheckboxesHtml(['codex'], ['codex', 'agy']);
  assert.ok(checks.includes('value="codex" checked'), checks);
  assert.ok(checks.includes('agy <span class="engine-installed">已装</span>'), checks);

  const rolesHtml = rolesCardHtml(
    [
      {
        name: 'planner',
        description: '<img src=x onerror=alert(1)>',
        agent: 'claude',
        model: 'opus',
        effort: 'high',
        sandbox: 'readonly',
        node_id: '',
        prompt: '',
      },
    ],
    [],
  );
  assert.ok(!rolesHtml.includes('<img src=x'), rolesHtml);
  assert.ok(rolesHtml.includes('&lt;img src=x onerror=alert(1)&gt;'), rolesHtml);
});

test('chat-helpers: durations, stage humanization, and attachment badges', () => {
  assert.equal(fmtDuration(45), '45 秒');
  assert.equal(fmtDuration(125), '2 分 5 秒');
  assert.equal(fmtCompactDuration(65), '1m05s');

  assert.equal(humanizeStage('queued', 'queued'), '等待节点接单');
  assert.equal(humanizeStage('Running codex（已静默 12s）', 'running'), '正在执行 · 已静默 12s');
  assert.equal(humanizeStage('', 'running'), '正在执行');

  assert.equal(attachmentBadgeLabel({ mime_type: 'image/png', name: 'a.png' }), 'IMG');
  assert.equal(attachmentBadgeLabel({ mime_type: 'application/pdf', name: 'doc.pdf' }), 'PDF');
  assert.equal(attachmentBadgeLabel({ mime_type: 'application/octet-stream', name: 'notes.md' }), 'MD');
  assert.equal(attachmentBadgeLabel({ mime_type: 'application/octet-stream', name: 'bin.dat' }), 'FILE');
});

test('chat-helpers: mergeById, node caps isolation, and suggest candidates', () => {
  const merged = mergeById(
    [{ id: 1, content: 'old' }, { id: 2, content: 'dup-old' }],
    [{ id: 2, content: 'dup-new' }, { id: 3, content: 'latest' }],
  );
  assert.deepEqual(
    merged.map((m) => [m.id, m.content]),
    [[1, 'old'], [2, 'dup-new'], [3, 'latest']],
  );

  const caps = parseNodeCaps('sandbox:readonly|isolation:bwrap|codex_net:0');
  assert.equal(nodeIsolationSummary(caps), 'OS只读隔离 (bwrap)');
  assert.equal(engineScopeLabel('codex', parseNodeCaps('sandbox:workspace-write|codex_net:0')), 'OS沙箱·断网');

  const state = {
    user: { id: 'u1' },
    tasks: [{ owner_id: 'u1', status: 'pending', sandbox: 'elevated' }],
    roles: [{ name: 'planner', description: '只读规划', sandbox: 'readonly', agent: 'claude' }],
    contacts: [{ username: 'bob', display_name: 'Bob' }],
    nodes: [{ id: 'pc-1', name: 'DevBox', online: true }],
  };
  const slashGroups = buildSuggestCandidates(state, '/', 'app');
  assert.ok(slashGroups.some((g) => g.items.some((it) => it.title === '/approve')));

  const atGroups = buildSuggestCandidates(state, '@', 'dev');
  assert.ok(atGroups.some((g) => g.items.some((it) => it.title === 'DevBox')));
  const peerGroups = buildSuggestCandidates(state, '@', 'bo');
  assert.ok(peerGroups.some((g) => g.items.some((it) => it.title === '@bob')));
});
