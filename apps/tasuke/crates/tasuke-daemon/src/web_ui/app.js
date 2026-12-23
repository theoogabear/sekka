// Tasuke Mobile/Web Client — zero-dependency ES module.
const state = {
  auth: { authenticated: false, pairing_required: true, local_name: '', allow_bypass: true },
  machines: [],
  sessions: [],
  selected: null, // { machine, id }
  transcript: [], // rendered entry models
  sessionMeta: null,
  draftAttachments: [],
  pendingByKey: new Map(), // `${machine}:${id}` -> count
  newChatMachine: '',
  search: '',
  collapsed: new Set(),
  completedOpen: false,
  es: null,
  reconnectDelay: 1000,
  reconnectTimer: null,
  sending: false,
};

const $ = (id) => document.getElementById(id);

function sessionKey(machine, id) {
  return `${machine}:${id}`;
}

function esc(s) {
  return String(s ?? '')
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');
}

function safeHref(url) {
  const trimmed = String(url ?? '').trim();
  if (trimmed.startsWith('/api/v1/') || trimmed.startsWith('https://') || trimmed.startsWith('http://')) {
    return trimmed;
  }
  return '';
}

function renderMarkdown(raw) {
  const text = String(raw ?? '').replaceAll('\r\n', '\n');
  const blocks = [];
  const fenceRe = /```([a-zA-Z0-9_+-]*)\n([\s\S]*?)```/g;
  let last = 0;
  let m;
  while ((m = fenceRe.exec(text)) !== null) {
    if (m.index > last) blocks.push({ kind: 'text', value: text.slice(last, m.index) });
    blocks.push({ kind: 'code', lang: m[1], value: m[2] });
    last = m.index + m[0].length;
  }
  if (last < text.length) blocks.push({ kind: 'text', value: text.slice(last) });

  return blocks.map((b) => {
    if (b.kind === 'code') {
      return `<pre><code>${esc(b.value.replace(/\n$/, ''))}</code></pre>`;
    }
    return b.value
      .split(/\n{2,}/)
      .map((para) => para.trim())
      .filter(Boolean)
      .map((para) => {
        const lines = para.split('\n');
        if (lines.every((l) => /^[-*]\s+/.test(l))) {
          return `<ul>${lines.map((l) => `<li>${renderInline(l.replace(/^[-*]\s+/, ''))}</li>`).join('')}</ul>`;
        }
        if (lines.every((l) => /^\d+\.\s+/.test(l))) {
          return `<ol>${lines.map((l) => `<li>${renderInline(l.replace(/^\d+\.\s+/, ''))}</li>`).join('')}</ol>`;
        }
        return `<p>${lines.map(renderInline).join('<br>')}</p>`;
      })
      .join('');
  }).join('');
}

function renderInline(line) {
  const parts = [];
  const codeRe = /`([^`\n]+)`/g;
  let last = 0;
  let m;
  while ((m = codeRe.exec(line)) !== null) {
    if (m.index > last) parts.push(renderInlineNonCode(line.slice(last, m.index)));
    parts.push(`<code>${esc(m[1])}</code>`);
    last = m.index + m[0].length;
  }
  if (last < line.length) parts.push(renderInlineNonCode(line.slice(last)));
  return parts.join('');
}

function renderInlineNonCode(text) {
  let out = esc(text);
  out = out.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (_, label, rawUrl) => {
    const href = safeHref(rawUrl.replaceAll('&amp;', '&'));
    if (!href) return label;
    return `<a href="${esc(href)}" target="_blank" rel="noopener noreferrer">${label}</a>`;
  });
  out = out.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
  return out;
}

async function api(path, opts = {}) {
  const headers = { ...(opts.headers || {}) };
  if (opts.body !== undefined && !headers['Content-Type']) {
    headers['Content-Type'] = 'application/json';
  }
  const resp = await fetch(path, {
    credentials: 'same-origin',
    ...opts,
    headers,
    body: opts.body === undefined ? undefined : typeof opts.body === 'string' ? opts.body : JSON.stringify(opts.body),
  });
  if (resp.status === 401) {
    state.auth.authenticated = false;
    closeEvents();
    showPairScreen();
    throw new Error('Pairing required');
  }
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok) {
    throw new Error(data.error || `Request failed (${resp.status})`);
  }
  return data;
}

function initTheme() {
  const saved = localStorage.getItem('tasuke-theme');
  if (saved === 'dark' || saved === 'light') {
    document.documentElement.dataset.theme = saved;
  }
  $('theme-toggle').addEventListener('click', () => {
    const cur = document.documentElement.dataset.theme;
    const next = cur === 'dark' ? 'light' : cur === 'light' ? 'dark' :
      (window.matchMedia('(prefers-color-scheme: light)').matches ? 'dark' : 'light');
    document.documentElement.dataset.theme = next;
    localStorage.setItem('tasuke-theme', next);
  });
}

function readPairHash() {
  const hash = window.location.hash || '';
  const match = hash.match(/[#&?]pair=([A-Za-z0-9-]+)/);
  if (!match) return '';
  history.replaceState(null, '', window.location.pathname + window.location.search);
  return match[1].toUpperCase();
}

function showPairScreen(errMsg = '') {
  $('app').classList.add('hidden');
  $('pair-screen').classList.remove('hidden');
  if (state.auth.local_name) {
    $('pair-subtitle').textContent = `Pair this browser with ${state.auth.local_name}`;
  }
  const errEl = $('pair-error');
  if (errMsg) {
    errEl.textContent = errMsg;
    errEl.classList.remove('hidden');
  } else {
    errEl.classList.add('hidden');
  }
}

function showApp() {
  $('pair-screen').classList.add('hidden');
  $('app').classList.remove('hidden');
  $('logout-btn').classList.toggle('hidden', !state.auth.pairing_required);
}

function setConnStatus(kind, label) {
  const el = $('conn-pill');
  el.textContent = label;
  el.className = `conn-pill ${kind}`;
}

async function boot() {
  initTheme();
  wireUi();

  const pairCode = readPairHash();
  if (pairCode) {
    $('pair-code').value = pairCode;
  }
  try {
    const status = await api('/api/v1/auth/status');
    state.auth = status;
    syncModeOptions();
    if (!status.authenticated) {
      showPairScreen();
      return;
    }
    showApp();
    await refreshAll();
    connectEvents();
  } catch (e) {
    showPairScreen(e.message || 'Could not reach Tasuke daemon');
  }
}

function syncModeOptions() {
  const sel = $('mode-select');
  const bypassOpt = sel.querySelector('option[value="bypass"]');
  if (bypassOpt) {
    bypassOpt.hidden = !state.auth.allow_bypass;
    bypassOpt.disabled = !state.auth.allow_bypass;
  }
  updateModeDangerStyle();
}

function updateModeDangerStyle() {
  $('mode-select').classList.toggle('danger', $('mode-select').value === 'bypass');
}

async function refreshAll() {
  const [fleetRes, sessRes] = await Promise.all([
    api('/api/v1/fleet'),
    api('/api/v1/sessions'),
  ]);
  state.machines = fleetRes.machines || [];
  state.auth.local_name = fleetRes.local_name || state.auth.local_name;
  state.auth.allow_bypass = fleetRes.allow_bypass !== false;
  state.sessions = sessRes.sessions || [];
  if (!state.newChatMachine) {
    const preferred = state.machines.find((m) => m.has_model && m.reachable) || state.machines[0];
    state.newChatMachine = preferred ? preferred.name : 'local';
  }
  syncModeOptions();
  renderMachineSelect();
  renderModelSelect();
  renderSidebar();
  renderEmptyState();
  renderApprovalBanner();
  if (state.selected) {
    renderHeader();
  }
}

function closeEvents() {
  if (state.reconnectTimer) {
    clearTimeout(state.reconnectTimer);
    state.reconnectTimer = null;
  }
  if (state.es) {
    state.es.close();
    state.es = null;
  }
}

function connectEvents() {
  closeEvents();
  setConnStatus('', 'Connecting');
  const es = new EventSource('/api/v1/events', { withCredentials: true });
  state.es = es;

  es.onopen = () => {
    state.reconnectDelay = 1000;
    setConnStatus('live', 'Live');
  };

  es.addEventListener('snapshot', (ev) => {
    try {
      const data = JSON.parse(ev.data);
      if (Array.isArray(data.sessions)) {
        state.sessions = data.sessions;
        renderSidebar();
        renderApprovalBanner();
      }
    } catch {}
  });

  es.addEventListener('daemon', (ev) => {
    try {
      const { machine, event } = JSON.parse(ev.data);
      handleDaemonEvent(machine, event);
    } catch {}
  });

  es.onerror = () => {
    setConnStatus('down', 'Reconnecting');
    es.close();
    state.es = null;
    if (!state.auth.authenticated) return;
    const wait = state.reconnectDelay;
    state.reconnectDelay = Math.min(state.reconnectDelay * 1.8, 15000);
    state.reconnectTimer = setTimeout(connectEvents, wait);
  };
}

function ensureSessionRow(machine, sid) {
  let row = state.sessions.find((s) => s.machine === machine && s.id === sid);
  if (!row) {
    row = {
      machine,
      is_local: machine === state.auth.local_name,
      id: sid,
      title: 'New conversation',
      project: null,
      created: Math.floor(Date.now() / 1000),
      updated: Math.floor(Date.now() / 1000),
      running: false,
      pinned: false,
      completed: false,
    };
    state.sessions.unshift(row);
  }
  return row;
}

function handleDaemonEvent(machine, ev) {
  if (!ev || !ev.kind) return;
  const isSelected = (sid) => state.selected && state.selected.machine === machine && state.selected.id === sid;

  if (ev.kind === 'session_updated') {
    const row = ensureSessionRow(machine, ev.session_id);
    row.running = !!ev.running;
    row.updated = Math.floor(Date.now() / 1000);
    if (!ev.running) state.pendingByKey.delete(sessionKey(machine, ev.session_id));
    if (isSelected(ev.session_id)) {
      if (state.sessionMeta) state.sessionMeta.running = !!ev.running;
      renderHeader();
      renderComposerButtons();
    }
    renderSidebar();
    renderApprovalBanner();
    return;
  }

  if (ev.kind === 'session_meta_changed') {
    const row = ensureSessionRow(machine, ev.session_id);
    if (ev.title !== undefined && ev.title !== null) row.title = ev.title;
    if (ev.pinned !== undefined && ev.pinned !== null) row.pinned = ev.pinned;
    if (ev.completed !== undefined && ev.completed !== null) row.completed = ev.completed;
    if (isSelected(ev.session_id) && state.sessionMeta) {
      if (ev.title !== undefined && ev.title !== null) state.sessionMeta.title = ev.title;
      if (ev.pinned !== undefined && ev.pinned !== null) state.sessionMeta.pinned = ev.pinned;
      if (ev.completed !== undefined && ev.completed !== null) state.sessionMeta.completed = ev.completed;
      renderHeader();
    }
    renderSidebar();
    return;
  }

  if (ev.kind === 'session_project_changed') {
    const row = ensureSessionRow(machine, ev.session_id);
    row.project = ev.project_id ?? null;
    renderSidebar();
    return;
  }

  if (ev.kind === 'turn_prompt') {
    const row = ensureSessionRow(machine, ev.session_id);
    row.running = true;
    row.completed = false;
    row.updated = ev.at || Math.floor(Date.now() / 1000);
    if ((!row.title || row.title === 'New conversation') && ev.text) {
      row.title = ev.text.trim().slice(0, 60);
    }
    if (isSelected(ev.session_id)) {
      const last = state.transcript[state.transcript.length - 1];
      if (!(last && last.kind === 'user' && last.text === ev.text)) {
        state.transcript.push({ kind: 'user', text: ev.text || '', attachments: ev.attachments || [] });
        renderTranscript(true);
      }
      renderComposerButtons();
    }
    renderSidebar();
    return;
  }

  if (ev.kind === 'turn_event' && ev.event) {
    const inner = ev.event;
    if (inner.type === 'tool_call' && inner.needs && (inner.needs.kind === 'ask' || inner.needs.kind === 'ask_root')) {
      const key = sessionKey(machine, ev.session_id);
      state.pendingByKey.set(key, (state.pendingByKey.get(key) || 0) + 1);
      renderSidebar();
      renderApprovalBanner();
    } else if (inner.type === 'tool_started' || inner.type === 'tool_output' || inner.type === 'turn_finished') {
      state.pendingByKey.delete(sessionKey(machine, ev.session_id));
      renderSidebar();
      renderApprovalBanner();
    }
    if (isSelected(ev.session_id)) {
      applyTurnEvent(inner);
      renderTranscript(true);
      renderComposerButtons();
    }
  }
}

function normalizeEntries(entries) {
  state.transcript = [];
  for (const e of entries || []) {
    if (e.entry === 'user') {
      state.transcript.push({ kind: 'user', text: e.text || '', attachments: e.attachments || [] });
    } else if (e.entry === 'event' && e.event) {
      applyTurnEvent(e.event);
    }
  }
  const pending = state.transcript.filter((i) => i.kind === 'tool' && i.pending).length;
  if (state.selected) {
    const key = sessionKey(state.selected.machine, state.selected.id);
    if (pending > 0) state.pendingByKey.set(key, pending);
    else state.pendingByKey.delete(key);
  }
}

function applyTurnEvent(ev) {
  const k = ev.type;
  if (k === 'text_delta') {
    let last = state.transcript[state.transcript.length - 1];
    if (!last || last.kind !== 'assistant' || last.done) {
      last = { kind: 'assistant', text: '', done: false };
      state.transcript.push(last);
    }
    last.text += ev.text || '';
  } else if (k === 'steered') {
    const last = state.transcript[state.transcript.length - 1];
    if (last && last.kind === 'assistant') last.done = true;
    state.transcript.push({ kind: 'user', text: ev.text || '', attachments: ev.attachments || [] });
  } else if (k === 'reasoning_delta') {
    let last = state.transcript[state.transcript.length - 1];
    if (!last || last.kind !== 'reasoning') {
      last = { kind: 'reasoning', text: '' };
      state.transcript.push(last);
    }
    last.text += ev.text || '';
  } else if (k === 'tool_call') {
    const exists = state.transcript.find((i) => i.kind === 'tool' && i.id === ev.id);
    if (exists) return;
    const needs = ev.needs || { kind: 'none' };
    const pending = needs.kind === 'ask' || needs.kind === 'ask_root';
    state.transcript.push({
      kind: 'tool',
      id: ev.id,
      call: ev.call || {},
      needs,
      pending,
      status: pending ? 'pending' : 'running',
      output: null,
    });
  } else if (k === 'tool_started') {
    const t = state.transcript.find((i) => i.kind === 'tool' && i.id === ev.id);
    if (t) {
      t.pending = false;
      t.status = 'running';
    }
  } else if (k === 'tool_output') {
    const t = state.transcript.find((i) => i.kind === 'tool' && i.id === ev.id);
    if (t) {
      t.pending = false;
      t.output = ev.output || {};
      t.status = t.output.status || 'done';
    }
  } else if (k === 'notice') {
    state.transcript.push({ kind: 'notice', level: ev.level || 'info', text: ev.text || '' });
  } else if (k === 'error') {
    state.transcript.push({ kind: 'error', text: ev.text || 'Error' });
    if (state.sessionMeta) state.sessionMeta.running = false;
  } else if (k === 'turn_finished') {
    const last = state.transcript[state.transcript.length - 1];
    if (last && last.kind === 'assistant') last.done = true;
    for (const item of state.transcript) {
      if (item.kind === 'tool' && item.pending) {
        item.pending = false;
        item.status = 'cancelled';
      }
    }
    if (state.sessionMeta) state.sessionMeta.running = false;
  }
}

function renderSidebar() {
  const listEl = $('sidebar-list');
  const q = state.search.trim().toLowerCase();
  const filtered = state.sessions.filter((s) => {
    if (!q) return true;
    return (s.title || '').toLowerCase().includes(q)
      || (s.machine || '').toLowerCase().includes(q)
      || (s.project || '').toLowerCase().includes(q);
  });

  const waiting = [];
  const working = [];
  const pinned = [];
  const byMachine = new Map();
  const completed = [];

  for (const m of state.machines) {
    byMachine.set(m.name, []);
  }
  for (const s of filtered) {
    const hasPending = (state.pendingByKey.get(sessionKey(s.machine, s.id)) || 0) > 0;
    if (hasPending) waiting.push(s);
    else if (s.running) working.push(s);
    else if (s.pinned) pinned.push(s);
    else if (s.completed) completed.push(s);
    else {
      if (!byMachine.has(s.machine)) byMachine.set(s.machine, []);
      byMachine.get(s.machine).push(s);
    }
  }

  let html = '';
  const drawRows = (arr) => arr.map((s) => {
    const key = sessionKey(s.machine, s.id);
    const active = state.selected && state.selected.machine === s.machine && state.selected.id === s.id;
    const isWait = (state.pendingByKey.get(key) || 0) > 0;
    const dotClass = isWait ? 'waiting' : s.running ? 'running' : '';
    const title = s.title || 'New conversation';
    return `<button class="thread-row ${active ? 'active' : ''}" data-machine="${esc(s.machine)}" data-id="${esc(s.id)}" type="button">
      <div class="thread-row-top">
        <span class="status-dot ${dotClass}"></span>
        <span class="thread-row-title">${esc(title)}</span>
      </div>
      <div class="thread-row-sub">
        <span class="machine-pill">${esc(s.machine)}</span>
        ${s.project ? `<span>${esc(s.project)}</span>` : ''}
      </div>
    </button>`;
  }).join('');

  if (waiting.length) html += `<div class="group-hdr"><span>Waiting for you</span></div>${drawRows(waiting)}`;
  if (working.length) html += `<div class="group-hdr"><span>Working</span></div>${drawRows(working)}`;
  if (pinned.length) html += `<div class="group-hdr"><span>Pinned</span></div>${drawRows(pinned)}`;

  for (const [mName, items] of byMachine.entries()) {
    const mInfo = state.machines.find((m) => m.name === mName);
    const canNew = !mInfo || (mInfo.reachable && mInfo.has_model);
    const isOpen = q ? true : !state.collapsed.has(mName);
    html += `<div class="group-hdr">
      <button class="group-hdr-btn" data-toggle-group="${esc(mName)}" type="button">
        <span>${isOpen ? '▾' : '▸'}</span>
        <span>${esc(mName)}</span>
        <span>(${items.length})</span>
      </button>
      ${canNew ? `<button class="group-plus" data-new-machine="${esc(mName)}" type="button" title="New chat on ${esc(mName)}">+</button>` : ''}
    </div>`;
    if (isOpen) html += drawRows(items);
  }

  if (completed.length) {
    const open = q ? true : state.completedOpen;
    html += `<div class="group-hdr">
      <button class="group-hdr-btn" data-toggle-completed="1" type="button">
        <span>${open ? '▾' : '▸'}</span>
        <span>Completed (${completed.length})</span>
      </button>
    </div>`;
    if (open) html += drawRows(completed);
  }

  listEl.innerHTML = html || `<div class="empty-state"><p>No conversations yet.</p></div>`;
  listEl.querySelectorAll('.thread-row').forEach((btn) => {
    btn.addEventListener('click', () => openSession(btn.dataset.machine, btn.dataset.id));
  });
  listEl.querySelectorAll('[data-toggle-group]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const name = btn.dataset.toggleGroup;
      if (state.collapsed.has(name)) state.collapsed.delete(name);
      else state.collapsed.add(name);
      renderSidebar();
    });
  });
  listEl.querySelectorAll('[data-toggle-completed]').forEach((btn) => {
    btn.addEventListener('click', () => {
      state.completedOpen = !state.completedOpen;
      renderSidebar();
    });
  });
  listEl.querySelectorAll('[data-new-machine]').forEach((btn) => {
    btn.addEventListener('click', () => startNewChat(btn.dataset.newMachine));
  });
}

function renderApprovalBanner() {
  const banner = $('approval-banner');
  let total = 0;
  let firstKey = null;
  for (const [key, count] of state.pendingByKey.entries()) {
    if (count > 0) {
      total += count;
      if (!firstKey) firstKey = key;
    }
  }
  if (total === 0) {
    banner.classList.add('hidden');
    return;
  }
  $('approval-banner-text').textContent = total === 1
    ? '1 approval waiting across your fleet'
    : `${total} approvals waiting across your fleet`;
  banner.classList.remove('hidden');
  $('approval-banner-jump').onclick = () => {
    if (!firstKey) return;
    const idx = firstKey.lastIndexOf(':');
    const machine = firstKey.slice(0, idx);
    const id = firstKey.slice(idx + 1);
    openSession(machine, id);
  };
}

function renderEmptyState() {
  const container = $('empty-machines');
  if (!container) return;
  container.innerHTML = state.machines
    .filter((m) => m.reachable && m.has_model)
    .map((m) => `<button class="btn" data-empty-new="${esc(m.name)}" type="button">+ New on ${esc(m.name)}</button>`)
    .join('');
  container.querySelectorAll('[data-empty-new]').forEach((btn) => {
    btn.addEventListener('click', () => startNewChat(btn.dataset.emptyNew));
  });
}

function renderMachineSelect() {
  const sel = $('machine-select');
  const activeMachine = state.selected ? state.selected.machine : state.newChatMachine;
  sel.innerHTML = state.machines
    .filter((m) => m.reachable && m.has_model)
    .map((m) => `<option value="${esc(m.name)}" ${m.name === activeMachine ? 'selected' : ''}>${esc(m.name)}</option>`)
    .join('');
  sel.disabled = !!state.selected;
}

function renderModelSelect() {
  const sel = $('model-select');
  const mName = state.selected ? state.selected.machine : state.newChatMachine;
  const info = state.machines.find((m) => m.name === mName);
  const avail = info && info.available_models;
  const opts = [`<option value="">Default model</option>`];
  if (avail) {
    for (const loc of avail.local || []) {
      opts.push(`<option value="local::${esc(loc.id)}">${esc(loc.name || loc.id)}${loc.loaded ? ' ●' : ''}</option>`);
    }
    for (const prov of avail.cloud || []) {
      if (!prov.connected) continue;
      for (const cm of prov.models || []) {
        opts.push(`<option value="${esc(prov.provider)}::${esc(cm.id)}">${esc(prov.label)} · ${esc(cm.name || cm.id)}</option>`);
      }
    }
  }
  const prev = sel.value;
  sel.innerHTML = opts.join('');
  if (prev && [...sel.options].some((o) => o.value === prev)) sel.value = prev;
}

function renderHeader() {
  if (!state.selected) {
    $('thread-title').textContent = 'Tasuke';
    $('thread-meta').textContent = '';
    $('thread-menu-btn').classList.add('hidden');
    return;
  }
  const row = state.sessions.find((s) => s.machine === state.selected.machine && s.id === state.selected.id) || state.sessionMeta;
  $('thread-title').textContent = (row && row.title) || 'New conversation';
  const bits = [state.selected.machine];
  if (row && row.project) bits.push(row.project);
  if (row && row.running) bits.push('Working…');
  $('thread-meta').textContent = bits.join(' · ');
  $('thread-menu-btn').classList.remove('hidden');

  const menu = $('thread-menu');
  const pinBtn = menu.querySelector('[data-action="pin"]');
  const compBtn = menu.querySelector('[data-action="complete"]');
  if (pinBtn) pinBtn.textContent = row && row.pinned ? 'Unpin' : 'Pin to top';
  if (compBtn) compBtn.textContent = row && row.completed ? 'Reopen' : 'Mark completed';
}

function renderComposerButtons() {
  const row = state.selected
    ? state.sessions.find((s) => s.machine === state.selected.machine && s.id === state.selected.id) || state.sessionMeta
    : null;
  const busy = !!(row && row.running);
  // While it works, a message goes into the running turn.
  const writing = !!$('composer-input').value.trim() || state.draftAttachments.length > 0;
  $('send-btn').classList.toggle('hidden', busy && !writing);
  $('stop-btn').classList.toggle('hidden', !busy);
  $('send-btn').disabled = state.sending;
}

function renderDraftAttachments() {
  const el = $('draft-attachments');
  if (!state.draftAttachments.length) {
    el.classList.add('hidden');
    el.innerHTML = '';
    return;
  }
  el.classList.remove('hidden');
  el.innerHTML = state.draftAttachments.map((a, idx) =>
    `<span class="draft-chip"><span>${esc(a.name)}</span><button type="button" data-rm-att="${idx}" aria-label="Remove">×</button></span>`
  ).join('');
  el.querySelectorAll('[data-rm-att]').forEach((btn) => {
    btn.addEventListener('click', () => {
      state.draftAttachments.splice(Number(btn.dataset.rmAtt), 1);
      renderDraftAttachments();
    });
  });
}

function formatToolCall(call) {
  if (!call || !call.tool) return { label: 'Tool call', body: JSON.stringify(call, null, 2) };
  switch (call.tool) {
    case 'run_command':
      return { label: call.purpose || 'Run command', body: call.command || '' };
    case 'read_file':
      return { label: 'Read file', body: call.path || '' };
    case 'write_file':
      return { label: `Write ${call.path || 'file'}`, body: call.diff || `${call.path || ''}\n${(call.content || '').slice(0, 600)}` };
    case 'edit_file':
      return { label: `Edit ${call.path || 'file'}`, body: call.diff || `${call.path || ''}\n- ${(call.old || '').slice(0, 300)}\n+ ${(call.new || '').slice(0, 300)}` };
    default:
      return { label: call.tool.replaceAll('_', ' '), body: JSON.stringify(call, null, 2) };
  }
}

// Claude's questions: the choices, and room for an answer in one's own words.
function questionCard(item) {
  const qs = (item.call.questions || []).map((q, i) => {
    const kind = q.multi_select ? 'checkbox' : 'radio';
    const options = (q.options || []).map((o) => `<label class="choice">
        <input type="${kind}" name="q-${i}" value="${esc(o.label)}">
        <span>${esc(o.label)}${o.description ? `<small>${esc(o.description)}</small>` : ''}</span>
      </label>`).join('');
    return `<fieldset class="question" data-question="${esc(q.question)}"><legend>${esc(q.question)}</legend>
        ${options}<input class="approval-note" type="text" data-own placeholder="Or in your own words…"></fieldset>`;
  }).join('');
  return `<div class="tool-card pending" data-tool-id="${esc(item.id)}">
      <div class="tool-card-head"><span class="tool-card-badge pending">Question</span></div>
      ${qs}
      <div class="approval-actions">
        <button class="btn btn-sm" type="button" data-deny="${esc(item.id)}">Skip</button>
        <button class="btn btn-primary btn-sm" type="button" data-answer="${esc(item.id)}">Answer</button>
      </div>
    </div>`;
}

function planCard(item) {
  return `<div class="tool-card pending" data-tool-id="${esc(item.id)}">
      <div class="tool-card-head"><span class="tool-card-badge pending">Plan</span></div>
      <div class="msg-assistant">${renderMarkdown(item.call.plan || '')}</div>
      <div class="approval-actions">
        <input class="approval-note" type="text" placeholder="What to change…" data-note-for="${esc(item.id)}">
        <button class="btn btn-sm" type="button" data-deny="${esc(item.id)}">Keep planning</button>
        <button class="btn btn-primary btn-sm" type="button" data-allow="${esc(item.id)}">Go ahead</button>
      </div>
    </div>`;
}

// Every question needs an answer; null until then.
function readAnswers(card) {
  const answers = {};
  for (const q of card.querySelectorAll('[data-question]')) {
    const own = q.querySelector('[data-own]').value.trim();
    const picked = [...q.querySelectorAll('input:checked')].map((i) => i.value);
    if (own) picked.push(own);
    if (!picked.length) return null;
    // One choice: words typed replace it.
    const single = q.querySelector('input[type=radio]');
    answers[q.dataset.question] = single ? picked[picked.length - 1] : picked.join(', ');
  }
  return answers;
}

function renderTranscript(scrollBottom = false) {
  const el = $('messages');
  if (!state.selected) {
    return;
  }
  const parts = [];
  let i = 0;
  while (i < state.transcript.length) {
    const item = state.transcript[i];
    if (item.kind === 'tool' && !item.pending) {
      const start = i;
      while (i < state.transcript.length && state.transcript[i].kind === 'tool' && !state.transcript[i].pending) {
        i += 1;
      }
      const group = state.transcript.slice(start, i);
      const body = group.map((t) => {
        const info = formatToolCall(t.call);
        const out = t.output && t.output.text ? `\n→ ${t.output.text.slice(0, 800)}` : '';
        return `[${t.status}] ${info.label}\n${info.body}${out}`;
      }).join('\n\n---\n\n');
      parts.push(`<details class="drawer"><summary>Worked · ${group.length} step${group.length === 1 ? '' : 's'}</summary><div class="drawer-body">${esc(body)}</div></details>`);
      continue;
    }
    i += 1;

    if (item.kind === 'user') {
      let atts = '';
      if (item.attachments && item.attachments.length) {
        atts = `<div class="msg-user-atts">${item.attachments.map((a) => {
          const fname = (a.path || '').split('/').pop() || a.name;
          const url = `/api/v1/machines/${encodeURIComponent(state.selected.machine)}/sessions/${encodeURIComponent(state.selected.id)}/attachments/${encodeURIComponent(fname)}`;
          if ((a.mime || '').startsWith('image/') && a.mime !== 'image/svg+xml') {
            return `<img class="msg-att-img" src="${esc(url)}" alt="${esc(a.name)}" data-zoom="${esc(url)}">`;
          }
          return `<a class="msg-att-file" href="${esc(url)}" download="${esc(a.name)}">📎 ${esc(a.name)}</a>`;
        }).join('')}</div>`;
      }
      parts.push(`<div class="msg-user"><div>${esc(item.text).replaceAll('\n', '<br>')}</div>${atts}</div>`);
    } else if (item.kind === 'assistant') {
      const streaming = !item.done && state.sessionMeta && state.sessionMeta.running;
      parts.push(`<div class="msg-assistant ${streaming ? 'stream-cursor' : ''}">${renderMarkdown(item.text)}</div>`);
    } else if (item.kind === 'reasoning') {
      parts.push(`<details class="drawer"><summary>Thinking</summary><div class="drawer-body">${esc(item.text)}</div></details>`);
    } else if (item.kind === 'tool' && item.pending && item.call.tool === 'ask_user') {
      parts.push(questionCard(item));
    } else if (item.kind === 'tool' && item.pending && item.call.tool === 'review_plan') {
      parts.push(planCard(item));
    } else if (item.kind === 'tool' && item.pending) {
      const info = formatToolCall(item.call);
      const isRoot = item.needs && item.needs.kind === 'ask_root';
      const reason = (item.needs && item.needs.reason) || '';
      parts.push(`<div class="tool-card pending" data-tool-id="${esc(item.id)}">
        <div class="tool-card-head">
          <span class="tool-card-badge pending">${isRoot ? 'Root (local only)' : 'Needs approval'}</span>
          <span>${esc(info.label)}</span>
        </div>
        ${reason ? `<div class="thread-meta">${esc(reason)}</div>` : ''}
        <pre class="tool-code">${esc(info.body)}</pre>
        <div class="approval-actions">
          <input class="approval-note" type="text" placeholder="Optional note if denying…" data-note-for="${esc(item.id)}">
          <button class="btn btn-sm" type="button" data-deny="${esc(item.id)}">Deny</button>
          <button class="btn btn-primary btn-sm" type="button" data-allow="${esc(item.id)}" ${isRoot ? 'disabled title="Approve administrator actions on the machine itself"' : ''}>Allow</button>
        </div>
      </div>`);
    } else if (item.kind === 'error') {
      parts.push(`<div class="notice-line error">${esc(item.text)}</div>`);
    } else if (item.kind === 'notice') {
      parts.push(`<div class="notice-line">${esc(item.text)}</div>`);
    }
  }

  el.innerHTML = parts.join('') || `<div class="empty-state"><p>Ready on ${esc(state.selected.machine)}.</p></div>`;
  el.querySelectorAll('[data-allow]').forEach((btn) => {
    btn.addEventListener('click', () => decideTool(btn.dataset.allow, { kind: 'allow' }));
  });
  el.querySelectorAll('[data-answer]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const answers = readAnswers(btn.closest('.tool-card'));
      if (answers) decideTool(btn.dataset.answer, { kind: 'answer', answers });
      else showComposerError('Choose or type an answer to each question.');
    });
  });
  el.querySelectorAll('[data-deny]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const noteInput = el.querySelector(`[data-note-for="${CSS.escape(btn.dataset.deny)}"]`);
      const note = noteInput ? noteInput.value.trim() : '';
      decideTool(btn.dataset.deny, { kind: 'deny', note: note || null });
    });
  });
  el.querySelectorAll('[data-zoom]').forEach((img) => {
    img.addEventListener('click', () => {
      $('lightbox-img').src = img.dataset.zoom;
      $('lightbox').classList.remove('hidden');
    });
  });
  if (scrollBottom) el.scrollTop = el.scrollHeight;
}

async function openSession(machine, id) {
  setDrawerOpen(false);
  state.selected = { machine, id };
  state.newChatMachine = machine;
  $('composer-error').classList.add('hidden');
  renderSidebar();
  renderMachineSelect();
  renderModelSelect();
  renderHeader();
  try {
    const res = await api(`/api/v1/machines/${encodeURIComponent(machine)}/sessions/${encodeURIComponent(id)}`);
    state.sessionMeta = res.session || { machine, id, title: 'Conversation', running: false };
    normalizeEntries(res.entries || []);
    renderHeader();
    renderTranscript(true);
    renderComposerButtons();
    renderApprovalBanner();
  } catch (e) {
    showComposerError(e.message);
  }
}

async function startNewChat(machine) {
  setDrawerOpen(false);
  state.selected = null;
  state.sessionMeta = null;
  state.transcript = [];
  state.newChatMachine = machine;
  state.draftAttachments = [];
  renderDraftAttachments();
  renderMachineSelect();
  renderModelSelect();
  renderHeader();
  renderComposerButtons();
  $('messages').innerHTML = `<div class="empty-state"><h3>New conversation on ${esc(machine)}</h3><p>Type a message below to start.</p></div>`;
  $('composer-input').focus();
}

function showComposerError(msg) {
  const el = $('composer-error');
  if (!msg) {
    el.classList.add('hidden');
    return;
  }
  el.textContent = msg;
  el.classList.remove('hidden');
}

function parseModeValue(val) {
  if (val === 'look') return { act: false, permission_mode: 'manual' };
  if (val === 'auto') return { act: true, permission_mode: 'auto' };
  if (val === 'bypass') return { act: true, permission_mode: 'bypass' };
  return { act: true, permission_mode: 'manual' };
}

function parseModelValue(val) {
  if (!val) return {};
  const idx = val.indexOf('::');
  if (idx < 0) return {};
  const prefix = val.slice(0, idx);
  const id = val.slice(idx + 2);
  if (prefix === 'local') return { model: id };
  return { provider: prefix, model: id };
}

function fileToBase64(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const s = String(reader.result || '');
      const comma = s.indexOf(',');
      resolve(comma >= 0 ? s.slice(comma + 1) : s);
    };
    reader.onerror = () => reject(new Error(`Could not read ${file.name}`));
    reader.readAsDataURL(file);
  });
}

async function sendTurn() {
  const input = $('composer-input');
  const text = input.value.trim();
  if (!text && !state.draftAttachments.length) return;
  showComposerError('');
  state.sending = true;
  renderComposerButtons();

  try {
    let target = state.selected;
    if (!target) {
      const machine = $('machine-select').value || state.newChatMachine || state.auth.local_name || 'local';
      const created = await api(`/api/v1/machines/${encodeURIComponent(machine)}/sessions`, { method: 'POST', body: {} });
      target = { machine: created.machine, id: created.session_id };
      state.selected = target;
      state.sessionMeta = ensureSessionRow(target.machine, target.id);
      state.transcript = [];
      renderMachineSelect();
      renderHeader();
    }

    const uploaded = [];
    for (const file of state.draftAttachments) {
      const data_b64 = await fileToBase64(file);
      const att = await api(
        `/api/v1/machines/${encodeURIComponent(target.machine)}/sessions/${encodeURIComponent(target.id)}/attachments`,
        { method: 'POST', body: { name: file.name, mime: file.type || 'application/octet-stream', data_b64 } },
      );
      uploaded.push(att);
    }

    const base = `/api/v1/machines/${encodeURIComponent(target.machine)}/sessions/${encodeURIComponent(target.id)}`;
    const row = state.sessions.find((s) => s.machine === target.machine && s.id === target.id) || state.sessionMeta;
    if (row && row.running) {
      // If the turn can't take it, the message stays in the composer with the reason.
      const id = `web-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
      await api(`${base}/steer`, { method: 'POST', body: { id, text, attachments: uploaded } });
    } else {
      const mode = parseModeValue($('mode-select').value);
      const model = parseModelValue($('model-select').value);
      const effort = $('effort-select').value || undefined;
      await api(`${base}/turns`, {
        method: 'POST',
        body: {
          text,
          act: mode.act,
          permission_mode: mode.permission_mode,
          ...model,
          thinking_effort: effort,
          attachments: uploaded,
        },
      });
    }

    input.value = '';
    input.style.height = 'auto';
    state.draftAttachments = [];
    renderDraftAttachments();
    if (state.sessionMeta) state.sessionMeta.running = true;
    renderComposerButtons();
    renderSidebar();
  } catch (e) {
    showComposerError(e.message);
  } finally {
    state.sending = false;
    renderComposerButtons();
  }
}

async function stopTurn() {
  if (!state.selected) return;
  try {
    await api(
      `/api/v1/machines/${encodeURIComponent(state.selected.machine)}/sessions/${encodeURIComponent(state.selected.id)}/cancel`,
      { method: 'POST', body: {} },
    );
  } catch (e) {
    showComposerError(e.message);
  }
}

async function decideTool(callId, decision) {
  if (!state.selected) return;
  try {
    await api(
      `/api/v1/machines/${encodeURIComponent(state.selected.machine)}/sessions/${encodeURIComponent(state.selected.id)}/decide`,
      { method: 'POST', body: { call_id: callId, decision } },
    );
    const t = state.transcript.find((i) => i.kind === 'tool' && i.id === callId);
    if (t) {
      t.pending = false;
      t.status = decision.kind === 'deny' ? 'denied' : 'running';
    }
    state.pendingByKey.delete(sessionKey(state.selected.machine, state.selected.id));
    renderTranscript(false);
    renderSidebar();
    renderApprovalBanner();
  } catch (e) {
    showComposerError(e.message);
  }
}

function setDrawerOpen(open) {
  $('sidebar').classList.toggle('open', open);
  $('sidebar-backdrop').classList.toggle('hidden', !open);
}

function wireUi() {
  $('pair-form').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const code = $('pair-code').value.trim();
    const label = $('pair-label').value.trim() || navigator.platform || 'Browser';
    $('pair-submit').disabled = true;
    try {
      const res = await api('/api/v1/auth/pair', { method: 'POST', body: { code, label } });
      state.auth.authenticated = !!res.authenticated;
      showApp();
      await refreshAll();
      connectEvents();
    } catch (e) {
      showPairScreen(e.message);
    } finally {
      $('pair-submit').disabled = false;
    }
  });

  $('logout-btn').addEventListener('click', async () => {
    try { await api('/api/v1/auth/logout', { method: 'POST', body: {} }); } catch {}
    state.auth.authenticated = false;
    closeEvents();
    showPairScreen();
  });

  $('sidebar-open').addEventListener('click', () => setDrawerOpen(true));
  $('sidebar-close').addEventListener('click', () => setDrawerOpen(false));
  $('sidebar-backdrop').addEventListener('click', () => setDrawerOpen(false));
  $('refresh-btn').addEventListener('click', () => refreshAll().catch((e) => showComposerError(e.message)));

  $('search-input').addEventListener('input', (ev) => {
    state.search = ev.target.value;
    renderSidebar();
  });

  $('machine-select').addEventListener('change', (ev) => {
    state.newChatMachine = ev.target.value;
    renderModelSelect();
  });

  $('mode-select').addEventListener('change', async (ev) => {
    updateModeDangerStyle();
    if (state.selected && state.sessionMeta && state.sessionMeta.running) {
      const mode = parseModeValue(ev.target.value);
      try {
        await api(
          `/api/v1/machines/${encodeURIComponent(state.selected.machine)}/sessions/${encodeURIComponent(state.selected.id)}/mode`,
          { method: 'POST', body: mode },
        );
      } catch {}
    }
  });

  $('attach-btn').addEventListener('click', () => $('file-input').click());
  $('file-input').addEventListener('change', (ev) => {
    for (const f of ev.target.files || []) {
      state.draftAttachments.push(f);
    }
    ev.target.value = '';
    renderDraftAttachments();
    renderComposerButtons();
  });

  const input = $('composer-input');
  input.addEventListener('input', () => {
    input.style.height = 'auto';
    input.style.height = `${Math.min(input.scrollHeight, 180)}px`;
    renderComposerButtons();
  });
  input.addEventListener('keydown', (ev) => {
    if (ev.key === 'Enter' && !ev.shiftKey && !window.matchMedia('(pointer: coarse)').matches) {
      ev.preventDefault();
      sendTurn();
    }
  });
  $('send-btn').addEventListener('click', sendTurn);
  $('stop-btn').addEventListener('click', stopTurn);

  $('thread-menu-btn').addEventListener('click', (ev) => {
    ev.stopPropagation();
    $('thread-menu').classList.toggle('hidden');
  });
  document.addEventListener('click', () => $('thread-menu').classList.add('hidden'));
  $('thread-menu').addEventListener('click', async (ev) => {
    const btn = ev.target.closest('button[data-action]');
    if (!btn || !state.selected) return;
    const action = btn.dataset.action;
    const row = state.sessions.find((s) => s.machine === state.selected.machine && s.id === state.selected.id) || state.sessionMeta;
    const path = `/api/v1/machines/${encodeURIComponent(state.selected.machine)}/sessions/${encodeURIComponent(state.selected.id)}`;
    try {
      if (action === 'pin') {
        await api(path, { method: 'PATCH', body: { pinned: !(row && row.pinned) } });
      } else if (action === 'complete') {
        await api(path, { method: 'PATCH', body: { completed: !(row && row.completed) } });
      } else if (action === 'rename') {
        const next = prompt('Rename conversation', (row && row.title) || '');
        if (next && next.trim()) {
          await api(path, { method: 'PATCH', body: { title: next.trim() } });
        }
      }
    } catch (e) {
      showComposerError(e.message);
    }
  });

  $('lightbox').addEventListener('click', () => {
    $('lightbox').classList.add('hidden');
    $('lightbox-img').src = '';
  });
}

boot();
