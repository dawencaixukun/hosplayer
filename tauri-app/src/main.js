import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

const $ = (id) => document.getElementById(id);

const state = {
  snap: null,
  waveform: null,
  waveformReqSeq: 0,
  trimStart: 0,
  trimEnd: 0,
  dragging: null,
  capturingAction: null,
  inSettings: false,
  toastTimer: null,
  packListSig: '',
  hotkeySig: '',
  // 实时播放进度追踪（同时支持发送播放、双击本地试听、试听选段）
  playStartedAt: 0,
  playTotalMs: 0,
  playActiveKey: '',
  playActiveLabel: '',
  playActiveKind: '',
  playRaf: null,
  doneFlashUntil: 0,
  doneTimer: null,
  playheadRatio: null,
  // 系统内录实时状态
  recording: false,
  recElapsedS: 0,
  recLevel: 0,
  recDevice: '',
  dereverbing: false,
  dereverbPct: 0,
  dereverbLabel: '',
  renameTargetIdx: null,
  deleteTargetIdx: null,
  ctxTargetIdx: null,
  zipPreview: null,
  zipImporting: false,
  scrubbing: false,
  scrubRatio: null,
  scrubOriginRatio: null,
  scrubSettling: false,
  scrubKeyTimer: null,
  creatingFolder: false,
  creatingFolderBase: '',
  newFolderName: '',
  newFolderError: '',
  newDirFlashPath: '',
  newDirFlashBase: '',
  newDirFlash: false,
  newDirFlashTimer: null,
  presetPending: null,
  loudnessError: '',
  loudnessDebounce: null,
  pendingSeekRatio: null,
};

const HOTKEY_ROWS = [
  { action: 'play', title: '播放 / 停止语音包', desc: '按一下推进 CABLE 播放，播放中再按一下立即停止（含耳返）' },
  { action: 'preview', title: '本地试听', desc: '仅从扬声器/耳机试听，不进入微信' },
  { action: 'record', title: '系统内录（开始/停止）', desc: '直接录制电脑内部声音，按一下开始、再按停止并弹重命名' },
  { action: 'prev_pack', title: '上一个语音包', desc: '循环切换到上一条' },
  { action: 'next_pack', title: '下一个语音包', desc: '循环切换到下一条' },
  { action: 'toggle_mode', title: '切换虚拟麦 / 真麦', desc: '临时需要语音通话时切回真实麦克风' },
  { action: 'quit', title: '退出程序', desc: '安全退出并自动切回真实麦克风' },
];

function showToast(msg, isError = false) {
  const el = $('toast');
  el.textContent = msg;
  el.classList.toggle('error', isError);
  el.classList.remove('hidden');
  clearTimeout(state.toastTimer);
  state.toastTimer = setTimeout(() => el.classList.add('hidden'), 2400);
}

function fmtCombo(c) {
  if (!c) return '';
  return c
    .split('+')
    .map((p) => (p.length <= 3 ? p.toUpperCase() : p[0].toUpperCase() + p.slice(1)))
    .join('+');
}

function comboFromKeyEvent(e) {
  const k = e.key.toLowerCase();
  if (['control', 'alt', 'shift', 'meta'].includes(k)) return null;
  if (k === 'escape' && !e.ctrlKey && !e.altKey && !e.shiftKey) return 'esc';

  let key = k;
  if (k === ' ') key = 'space';
  else if (k === 'arrowleft') key = 'left';
  else if (k === 'arrowright') key = 'right';
  else if (k === 'arrowup') key = 'up';
  else if (k === 'arrowdown') key = 'down';
  else if (k === '-') key = 'minus';
  else if (k.length === 1 && /^[a-z0-9\[\];',.\/=\\`]$/.test(k)) key = k;
  else if (/^f([1-9]|1[0-2])$/.test(k)) key = k;
  else if (['enter', 'tab', 'backspace', 'delete', 'home', 'end', 'pageup', 'pagedown', 'insert'].includes(k)) key = k;
  else return null;

  const mods = [];
  if (e.ctrlKey) mods.push('ctrl');
  if (e.altKey) mods.push('alt');
  if (e.shiftKey) mods.push('shift');
  return [...mods, key].join('+');
}

// ============================================================ 实时进度条 & 倒计时
function getActiveTrack(snap) {
  if (!snap) return null;
  if (snap.playing && snap.playing_dur_s) {
    const name = snap.playing_pack || '';
    return {
      key: `play:${name}`,
      kind: 'play',
      label: `正在播放 ${name}`,
      durMs: Math.max(snap.playing_dur_s * 1000, 100),
    };
  }
  if (snap.previewing && snap.preview_dur_s && snap.preview_kind !== 'monitor') {
    const name = snap.preview_pack || '';
    const isSlice = snap.preview_kind === 'slice';
    return {
      key: `prev:${snap.preview_kind || 'full'}:${name}`,
      kind: snap.preview_kind || 'full',
      label: `${isSlice ? '正在试听选段' : '正在试听'} ${name}`,
      durMs: Math.max(snap.preview_dur_s * 1000, 100),
    };
  }
  return null;
}

function syncPlaybackProgress(snap) {
  const active = getActiveTrack(snap);
  if (active) {
    if (!state.playStartedAt || state.playActiveKey !== active.key) {
      state.playActiveKey = active.key;
      state.playActiveLabel = active.label;
      state.playActiveKind = active.kind;
      state.playTotalMs = active.durMs;
      const r = state.pendingSeekRatio != null ? state.pendingSeekRatio : 0;
      state.pendingSeekRatio = null;
      state.playStartedAt = performance.now() - r * state.playTotalMs;
      state.doneFlashUntil = 0;
      clearTimeout(state.doneTimer);
      startProgressLoop();
    } else {
      state.playActiveLabel = active.label;
      state.playTotalMs = active.durMs;
    }
  } else if (state.playStartedAt) {
    stopProgressLoop();
  }
  updateProgressUI();
}

function startProgressLoop() {
  cancelAnimationFrame(state.playRaf);
  const tick = () => {
    if (!state.playStartedAt) return;
    updateProgressUI();
    state.playRaf = requestAnimationFrame(tick);
  };
  state.playRaf = requestAnimationFrame(tick);
}

function stopProgressLoop() {
  cancelAnimationFrame(state.playRaf);
  state.playStartedAt = 0;
  state.playActiveKey = '';
  state.playActiveLabel = '';
  state.playActiveKind = '';
  state.playheadRatio = null;
  state.pendingSeekRatio = null;
  state.scrubbing = false;
  state.scrubRatio = null;
  state.scrubOriginRatio = null;
  state.scrubSettling = false;
  clearTimeout(state.scrubKeyTimer);
  const fill = $('progress-fill');
  if (fill && !state.recording) fill.style.width = '0%';
  drawWaveform();
}

function flashPlayDone() {
  stopProgressLoop();
  state.doneFlashUntil = performance.now() + 2600;
  updateProgressUI();
  if (state.snap) renderStatusPill(state.snap);
  clearTimeout(state.doneTimer);
  state.doneTimer = setTimeout(() => {
    state.doneFlashUntil = 0;
    updateProgressUI();
    if (state.snap) renderStatusPill(state.snap);
  }, 2650);
}

function updateProgressUI() {
  const strip = $('progress-strip');
  const fill = $('progress-fill');
  const label = $('progress-label');
  const timeEl = $('progress-time');
  const recCancel = $('btn-rec-cancel');
  const recStop = $('btn-rec-stop');
  const playStop = $('btn-play-stop');
  const snap = state.snap;

  if (state.recording) {
    strip.className = 'progress-strip recording';
    const pct = Math.min(Math.max(state.recLevel * 140, 2), 100);
    fill.style.width = `${pct.toFixed(0)}%`;
    const mm = String(Math.floor(state.recElapsedS / 60)).padStart(2, '0');
    const ss = (state.recElapsedS % 60).toFixed(1).padStart(4, '0');
    label.textContent = '正在内录系统声音…';
    timeEl.textContent = `${mm}:${ss}`;
    playStop.classList.add('hidden');
    recCancel.classList.remove('hidden');
    recStop.classList.remove('hidden');
    return;
  }
  recCancel.classList.add('hidden');
  recStop.classList.add('hidden');

  if (state.dereverbing) {
    strip.className = 'progress-strip playing';
    fill.style.width = `${Math.round(Math.min(Math.max(state.dereverbPct, 0.02), 1) * 100)}%`;
    label.textContent = state.dereverbLabel || '正在 AI 去回响…';
    timeEl.textContent = `${Math.round(Math.min(Math.max(state.dereverbPct, 0), 1) * 100)}%`;
    playStop.classList.add('hidden');
    return;
  }

  const isDone = performance.now() < state.doneFlashUntil;
  if (state.playStartedAt && state.playTotalMs > 0) {
    const elapsed = performance.now() - state.playStartedAt;
    const liveRatio = Math.min(Math.max(elapsed / state.playTotalMs, 0), 1);
    const scrubbing = state.scrubbing && state.scrubRatio != null;
    const ratio = scrubbing ? state.scrubRatio : liveRatio;
    const totalS = state.playTotalMs / 1000;
    const remain = Math.max((state.playTotalMs - elapsed) / 1000, 0);
    strip.className = 'progress-strip playing'
      + (scrubbing ? ' scrubbing' : '')
      + (state.scrubSettling ? ' settling' : '');
    fill.style.width = `${(ratio * 100).toFixed(1)}%`;
    label.textContent = state.playActiveLabel || `正在播放 ${snap?.playing_pack || ''}`;
    timeEl.textContent = scrubbing
      ? `${(ratio * totalS).toFixed(1)}s / ${totalS.toFixed(1)}s`
      : `剩余 ${remain.toFixed(1)}s`;
    playStop.classList.remove('hidden');
    if (state.playActiveKind === 'slice' && state.waveform?.duration_s > 0) {
      const t = state.trimStart + ratio * (state.trimEnd - state.trimStart);
      state.playheadRatio = Math.min(Math.max(t / state.waveform.duration_s, 0), 1);
    } else {
      state.playheadRatio = ratio;
    }
    if (!state.inSettings) drawWaveform();
    return;
  }
  playStop.classList.add('hidden');

  state.playheadRatio = null;
  if (isDone) {
    strip.className = 'progress-strip done';
    fill.style.width = '100%';
    label.textContent = '✓ 播放完毕，可以松开发送';
    timeEl.textContent = '';
    return;
  }

  strip.className = 'progress-strip';
  fill.style.width = '0%';
  if (snap?.mode_on && snap?.mic_is_cable && snap?.stream_ok) {
    label.textContent = `就绪 · 按 ${fmtCombo(snap.hotkeys.play)} 直接播放`;
    timeEl.textContent = snap.packs[snap.pack_idx] ? `${snap.packs[snap.pack_idx].duration_s.toFixed(2)}s` : '';
  } else if (snap?.cable_ready) {
    label.textContent = `当前真麦 · 按 ${fmtCombo(snap.hotkeys.play)} 自动切虚拟麦并播放`;
    timeEl.textContent = snap.packs[snap.pack_idx] ? `${snap.packs[snap.pack_idx].duration_s.toFixed(2)}s` : '';
  } else {
    label.textContent = '未检测到 VB-Cable 虚拟声卡';
    timeEl.textContent = '';
  }
}

// ============================================================ 状态渲染
function renderStatusPill(snap) {
  const isDone = performance.now() < state.doneFlashUntil;
  let pillCls = 'slate';
  let pillText = '真实麦克风';
  if (snap.error) {
    if (snap.error.includes('已自动恢复')) {
      pillCls = 'amber';
      pillText = '已自动恢复';
    } else {
      pillCls = 'red';
      pillText = '语音包不可用';
    }
  } else if (snap.recording) {
    pillCls = 'red playing';
    pillText = '系统内录中';
  } else if (snap.playing) {
    pillCls = 'green playing';
    pillText = '正在播放…';
  } else if (snap.previewing && snap.preview_kind !== 'monitor') {
    pillCls = 'green playing';
    pillText = '正在试听…';
  } else if (isDone && snap.mode_on) {
    pillCls = 'green';
    pillText = '✓ 已播完';
  } else if (snap.mode_on && snap.stream_ok && snap.mic_is_cable) {
    pillCls = 'green';
    pillText = '语音包 · CABLE';
  } else if (snap.mode_on) {
    pillCls = 'red';
    pillText = '语音包异常';
  }

  $('status-pill').className = `status-pill ${pillCls}`;
  $('status-text').textContent = pillText;
}

// 目录面包屑：语音包 › 抖音 › 搞笑（当前段加粗不可点；超过 4 段中间折叠成 …，… 可点开被折叠的段）
let crumbMenuEl = null;
let crumbMenuBtn = null;
function closeCrumbMenu() {
  if (crumbMenuBtn) {
    crumbMenuBtn.removeAttribute('aria-expanded');
    crumbMenuBtn = null;
  }
  if (crumbMenuEl) {
    crumbMenuEl.remove();
    crumbMenuEl = null;
  }
}
document.addEventListener('click', (e) => {
  if (crumbMenuEl && !e.target.closest('.crumb-menu') && !e.target.closest('.crumb-ellipsis-btn')) closeCrumbMenu();
});
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && crumbMenuEl) {
    e.preventDefault();
    closeCrumbMenu();
  }
});
// fixed 定位的菜单：窗口缩放 / 列表滚动 / 失焦时跟按钮脱位，直接关掉
window.addEventListener('resize', closeCrumbMenu);
window.addEventListener('scroll', closeCrumbMenu, true);
window.addEventListener('blur', closeCrumbMenu);
function renderDirCrumbs(curDir) {
  const el = $('dir-crumbs');
  const up = $('btn-dir-up');
  if (!el) return;
  closeCrumbMenu();
  const segs = curDir ? curDir.split('/').filter(Boolean) : [];
  if (up) up.classList.toggle('hidden', segs.length === 0);
  el.innerHTML = '';
  const root = document.createElement('button');
  root.type = 'button';
  root.className = 'crumb' + (segs.length === 0 ? ' current' : '');
  root.textContent = '语音包';
  if (segs.length) root.addEventListener('click', () => invoke('set_dir', { dir: '' }).catch((e) => showToast(String(e), true)));
  el.appendChild(root);
  // 被折叠的段：除「语音包」和最后两段之外的全部段
  const foldedSegs = segs.slice(0, Math.max(segs.length - 2, 0)).map((name, i) => ({
    name,
    path: segs.slice(0, i + 1).join('/'),
  }));
  let items;
  if (segs.length >= 4) {
    const tail = segs.slice(-2).map((name, k) => ({
      name,
      path: segs.slice(0, segs.length - 2 + k + 1).join('/'),
    }));
    items = [{ ellipsis: true }, ...tail];
  } else {
    items = segs.map((name, i) => ({ name, path: segs.slice(0, i + 1).join('/') }));
  }
  items.forEach((it, idx) => {
    const sep = document.createElement('span');
    sep.className = 'crumb-sep';
    sep.textContent = '›';
    el.appendChild(sep);
    if (it.ellipsis) {
      const dots = document.createElement('button');
      dots.type = 'button';
      dots.className = 'crumb-ellipsis-btn';
      dots.textContent = '…';
      dots.title = '展开被折叠的目录';
      dots.setAttribute('aria-haspopup', 'menu');
      dots.addEventListener('click', (e) => {
        e.stopPropagation();
        if (crumbMenuEl) { closeCrumbMenu(); return; }
        const menu = document.createElement('div');
        menu.className = 'crumb-menu';
        menu.setAttribute('role', 'menu');
        foldedSegs.forEach((s) => {
          const b = document.createElement('button');
          b.type = 'button';
          b.className = 'crumb-menu-item';
          b.setAttribute('role', 'menuitem');
          b.textContent = s.name;
          b.addEventListener('click', () => {
            closeCrumbMenu();
            invoke('set_dir', { dir: s.path }).catch((err) => showToast(String(err), true));
          });
          menu.appendChild(b);
        });
        // 菜单必须挂到 body：.dir-crumbs 为 nowrap 截断设了 overflow:hidden，挂在里面会被裁掉
        document.body.appendChild(menu);
        // 挂上去后量一次尺寸再定位：右边放不下就内收，下面放不下就翻到按钮上方
        const rect = dots.getBoundingClientRect();
        const mw = menu.offsetWidth || 120;
        const mh = menu.offsetHeight || 0;
        const vw = window.innerWidth || 1024;
        const vh = window.innerHeight || 768;
        let left = rect.left;
        let top = rect.bottom + 4;
        let origin = 'top left';
        if (left + mw > vw - 8) left = Math.max(8, vw - mw - 8);
        if (top + mh > vh - 8) {
          top = Math.max(8, rect.top - mh - 4);
          origin = 'bottom left';
        }
        menu.style.position = 'fixed';
        menu.style.left = `${Math.round(left)}px`;
        menu.style.top = `${Math.round(top)}px`;
        menu.style.transformOrigin = origin;
        crumbMenuEl = menu;
        crumbMenuBtn = dots;
        dots.setAttribute('aria-expanded', 'true');
      });
      el.appendChild(dots);
      return;
    }
    const isCur = idx === items.length - 1;
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'crumb' + (isCur ? ' current' : '');
    b.textContent = it.name;
    if (!isCur) b.addEventListener('click', () => invoke('set_dir', { dir: it.path }).catch((e) => showToast(String(e), true)));
    el.appendChild(b);
  });
}

// 当前目录的显示名（根目录 → 语音包根目录），用于导入完成提示
function dirLabel(curDir) {
  return curDir ? `${curDir.replace(/\//g, '/')}` : '语音包根目录';
}

function renderSnapshot(snap) {
  const prevIdx = state.snap?.pack_idx;
  state.snap = snap;
  state.recording = Boolean(snap.recording);

  const btnRec = $('btn-record');
  btnRec.classList.toggle('recording', state.recording);
  $('btn-record-label').textContent = state.recording ? '停止' : '内录';
  $('btn-import').disabled = state.recording;

  renderStatusPill(snap);

  // 低调路由切换按钮（日常不用点，只在临时开麦语音通话时切换真麦）
  const btnMode = $('btn-mode');
  btnMode.disabled = Boolean(snap.transitioning);
  if (snap.transitioning) {
    btnMode.textContent = '切换中…';
  } else if (snap.mode_on) {
    btnMode.textContent = '临时真麦';
    btnMode.className = 'btn btn-ghost btn-sm';
  } else {
    btnMode.textContent = '切虚拟麦';
    btnMode.className = 'btn btn-secondary btn-sm';
  }

  // 左侧目录视图：当前目录的子文件夹 + 只列当前目录的语音包（全局选中包不变）
  const curDir = snap.cur_dir || '';
  const dirs = snap.dirs || [];
  const packsInDir = snap.packs.filter((p) => (p.dir || '') === curDir);
  renderDirCrumbs(curDir);
  $('pack-count').textContent = packsInDir.length;
  const listEl = $('pack-list');
  // 编辑期间当前目录被外部删掉/回退：取消编辑（dir-fallback 事件已 toast）
  if (state.creatingFolder && state.creatingFolderBase !== curDir) {
    closeNewFolderEditor(false);
  }
  // 新建成功的文件夹：按自然序落位、只闪 600ms；切到别处后不再高亮
  if (state.newDirFlashPath && state.newDirFlashBase !== curDir) {
    state.newDirFlashPath = '';
    state.newDirFlash = false;
  }
  // 读不了的子目录（后端只给相对路径，文案这里统一拼一次）
  const listErrs = snap.dir_errors || [];
  const listSig = [
    curDir,
    dirs.map((d) => `${d.path}:${d.count}`).join(','),
    `F:${state.newDirFlashPath}${state.newDirFlash ? '*' : ''}`,
    packsInDir.map((p) => `${p.index}:${p.name}:${p.duration_s}:${p.adapted ? 1 : 0}:${p.short ? 1 : 0}`).join('|'),
    listErrs.length ? `E:${listErrs.join('|')}` : '',
  ].join('#');
  if (listSig !== state.packListSig) {
    state.packListSig = listSig;
    listEl.innerHTML = '';
    if (listErrs.length) {
      const errBox = document.createElement('div');
      errBox.className = 'pack-error';
      const badDir = listErrs[0] ? `${listErrs[0]} 子目录` : '语音包根目录';
      errBox.textContent = `读取目录失败：${badDir} 没有读取权限或已被移动`;
      const retry = document.createElement('button');
      retry.type = 'button';
      retry.className = 'retry-link';
      retry.textContent = '重试';
      retry.addEventListener('click', async () => {
        if (retry.disabled) return;
        retry.disabled = true;
        retry.textContent = '正在重试…';
        let next = null;
        try {
          next = await invoke('refresh_packs');
        } catch (_) { /* 刷新失败也照常重绘 */ }
        if (next && Array.isArray(next.dir_errors) && next.dir_errors.length) {
          showToast('仍然无法读取该目录，请检查权限', true);
        }
        // 无论成功失败都强制重绘一次：权限没改回来时按钮也恢复可点、有回执，别看着像死的
        state.packListSig = '';
        renderSnapshot(next || state.snap);
      });
      errBox.appendChild(retry);
      listEl.appendChild(errBox);
    }
    dirs.forEach((d) => {
      const row = document.createElement('div');
      row.className = 'pack-folder' + (state.newDirFlash && d.path === state.newDirFlashPath ? ' flash' : '');
      row.setAttribute('role', 'option');
      row.dataset.dir = d.path;
      row.innerHTML = `
        <span class="pack-folder-icon">📁</span>
        <span class="pack-folder-name"></span>
        <span class="pack-folder-count"></span>
        <span class="pack-folder-actions">
          <button class="folder-act-btn" data-act="menu" type="button" aria-haspopup="menu" aria-expanded="false">
            <svg viewBox="0 0 20 20" width="14" height="14" fill="currentColor" aria-hidden="true"><circle cx="4" cy="10" r="1.7"/><circle cx="10" cy="10" r="1.7"/><circle cx="16" cy="10" r="1.7"/></svg>
          </button>
        </span>`;
      row.querySelector('.pack-folder-name').textContent = d.name;
      row.querySelector('.pack-folder-count').textContent = `${d.count} 个`;
      // ⋯ 小按钮：开文件夹菜单，别进目录
      const menuBtn = row.querySelector('[data-act="menu"]');
      menuBtn.setAttribute('aria-label', `「${d.name}」文件夹菜单`);
      menuBtn.addEventListener('click', (e) => {
        e.stopPropagation();
        const rect = menuBtn.getBoundingClientRect();
        openFolderCtxMenu(rect.left, rect.bottom + 2, d, row, menuBtn);
      });
      // 右键同菜单（云端 tab 一期没有文件夹行操作，此处均为本地行）
      row.addEventListener('contextmenu', (e) => {
        e.preventDefault();
        e.stopPropagation();
        openFolderCtxMenu(e.clientX, e.clientY, d, row, menuBtn);
      });
      // 单击即进入；不改当前选中包
      row.addEventListener('click', () => invoke('set_dir', { dir: d.path }).catch((e) => showToast(String(e), true)));
      listEl.appendChild(row);
    });
    packsInDir.forEach((p) => {
      const item = document.createElement('div');
      item.className = 'pack-item';
      item.dataset.idx = String(p.index);
      item.setAttribute('role', 'option');
      const tags = [`${p.duration_s.toFixed(2)}s`];
      if (p.adapted) tags.push('已适配');
      item.innerHTML = `
        <div class="pack-item-name"></div>
        <div class="pack-item-meta">
          <span>${tags.join(' · ')}</span>
          ${p.short ? '<span class="tag-short">过短</span>' : ''}
        </div>`;
      item.querySelector('.pack-item-name').textContent = p.name;
      item.addEventListener('click', () => invoke('select_pack', { index: p.index }));
      item.addEventListener('dblclick', () => invoke('toggle_preview'));
      item.addEventListener('contextmenu', (e) => {
        e.preventDefault();
        e.stopPropagation();
        invoke('select_pack', { index: p.index });
        openCtxMenu(e.clientX, e.clientY, p.index);
      });
      listEl.appendChild(item);
    });
    if (!dirs.length && !packsInDir.length && !listErrs.length) {
      const empty = document.createElement('div');
      empty.className = 'pack-empty';
      const msg = document.createElement('div');
      msg.textContent = curDir ? '这个目录里还没有语音包' : '还没有语音包';
      const addBtn = document.createElement('button');
      addBtn.type = 'button';
      addBtn.className = 'btn btn-ink btn-xs pack-empty-add';
      addBtn.textContent = '+ 导入';
      addBtn.addEventListener('click', () => { if (typeof setImportMenu === 'function') setImportMenu(true); });
      empty.append(msg, addBtn);
      listEl.appendChild(empty);
    }
    // 进入/换目录：滚动回顶部（0ms，不做转场）
    listEl.scrollTop = 0;
    // 列表重建后把「新建文件夹」输入行重新挂到最上面（保留已输入内容）
    if (state.creatingFolder) attachNewFolderEditor(false);
    // 新建成功的那一行闪完前保证在可视区（列表长时要滚过去）
    if (state.newDirFlash && state.newDirFlashPath) {
      const flashRow = [...listEl.querySelectorAll('.pack-folder')].find((el) => el.dataset.dir === state.newDirFlashPath);
      if (flashRow) flashRow.scrollIntoView({ block: 'nearest' });
    }
  }
  listEl.querySelectorAll('.pack-item').forEach((el) => {
    const active = Number(el.dataset.idx) === snap.pack_idx;
    el.classList.toggle('active', active);
    el.setAttribute('aria-selected', String(active));
  });

  // 主角区（极简：只保留时长与已适配微信，不展示 dBFS 极客参数）
  const pack = snap.packs[snap.pack_idx] || null;
  const hasPacks = snap.packs.length > 0;
  const canSend = hasPacks && snap.cable_ready && !snap.transitioning;
  // ‹ › 只在当前目录内循环；选中包不在本目录时页码显示 — / N
  const dirPos = packsInDir.findIndex((p) => p.index === snap.pack_idx);
  $('btn-prev').disabled = packsInDir.length <= 1;
  $('btn-next').disabled = packsInDir.length <= 1;
  const btnPlay = $('btn-play');
  if (snap.playing) {
    btnPlay.disabled = false;
    btnPlay.textContent = '停止';
    btnPlay.className = 'btn btn-danger btn-sm';
    btnPlay.title = `立即停止播放与耳返（也可再按 ${fmtCombo(snap.hotkeys.play)}）`;
  } else {
    btnPlay.disabled = !canSend;
    btnPlay.textContent = '播放';
    btnPlay.className = 'btn btn-emerald btn-sm';
    btnPlay.title = canSend
      ? snap.mode_on
        ? `播放当前语音包（同步耳返与虚拟麦，${fmtCombo(snap.hotkeys.play)}）`
        : `将自动切到虚拟麦并播放（${fmtCombo(snap.hotkeys.play)}）`
      : '请先安装并启用 VB-Cable 虚拟声卡';
  }
  $('btn-trim-preview').disabled = !hasPacks;
  $('btn-trim-save').disabled = !hasPacks;
  $('btn-export-wav').disabled = !hasPacks;

  if (pack) {
    $('hero-index').textContent = dirPos >= 0
      ? `${dirPos + 1} / ${packsInDir.length}`
      : `— / ${packsInDir.length}`;
    $('hero-name').textContent = pack.name;
    const meta = [`${pack.duration_s.toFixed(2)}s`];
    if (pack.adapted) meta.push('已适配微信');
    if (pack.short) meta.push('时长偏短');
    $('hero-meta').textContent = meta.join('  ·  ');
  } else {
    $('hero-index').textContent = '0 / 0';
    $('hero-name').textContent = '暂无语音包';
    $('hero-meta').textContent = '点击左侧「+ 导入」或「● 内录」添加';
  }

  $('btn-trim-preview').textContent = snap.previewing && snap.preview_kind === 'slice' ? '停止试听' : '试听选段';

  // 提醒/错误条
  const alertEl = $('alert-box');
  if (snap.error) {
    alertEl.textContent = snap.error;
    alertEl.className = `alert-box ${snap.error.includes('已自动恢复') ? 'notice' : 'error'}`;
  } else if (snap.notice) {
    alertEl.textContent = snap.notice;
    alertEl.className = 'alert-box notice';
  } else {
    alertEl.className = 'alert-box hidden';
  }

  // 设备栏
  $('device-name').textContent = snap.mic_name || '（未知设备）';
  const dBadge = $('device-badge');
  if (snap.mic_is_cable) {
    dBadge.textContent = 'CABLE 虚拟麦';
    dBadge.className = 'badge badge-green';
  } else if (snap.mode_on) {
    dBadge.textContent = '真麦 · 异常';
    dBadge.className = 'badge badge-amber';
  } else {
    dBadge.textContent = '真麦';
    dBadge.className = 'badge badge-slate';
  }

  // 更新设置页数据（响度仪、快捷键、开关、延迟）
  renderSettings(snap, pack);

  // 同步进度条
  syncPlaybackProgress(snap);

  // 波形加载
  if (pack && (prevIdx !== snap.pack_idx || !state.waveform || state.waveform.name !== pack.name)) {
    loadWaveform(snap.pack_idx);
  } else if (!pack) {
    state.waveform = null;
    drawWaveform();
  }
}

// ============================================================ 设置页渲染与交互
function modelReady(snap, id) {
  return (snap?.models || []).find((m) => m.id === id)?.ready === true;
}
function fmtMB(bytes) { return bytes ? `${(bytes / 1024 / 1024).toFixed(0)}MB` : ''; }
function renderModels(snap) {
  const list = $('model-list');
  if (!list) return;
  list.innerHTML = '';
  for (const m of snap?.models || []) {
    const row = document.createElement('div'); row.className = 'model-row';
    const copy = document.createElement('div'); copy.className = 'setting-copy';
    const title = document.createElement('div'); title.className = 'setting-title';
    title.textContent = `${m.name}${m.size_bytes ? ` (${fmtMB(m.size_bytes)})` : ''}`;
    const desc = document.createElement('div'); desc.className = 'setting-desc';
    const srcLine = document.createElement('small');
    srcLine.textContent = m.current_source ? `当前源：${m.current_source}` : '';
    const errLine = document.createElement('small');
    if (m.error) {
      errLine.textContent = (m.error.includes('哈希') || m.error.includes('校验')) ? `校验未通过，已拒用：${m.error}` : m.error;
      errLine.style.cssText = 'color:#e5484d;font-weight:600';
    }
    desc.append(srcLine, errLine); copy.append(title, desc);
    const ctrl = document.createElement('div'); ctrl.className = 'setting-ctrl';
    if (m.ready) {
      const ok = document.createElement('span'); ok.textContent = '✓ 已就绪';
      ok.style.cssText = 'color:#2f9e44;font-weight:600'; ctrl.appendChild(ok);
    } else {
      const btn = document.createElement('button'); btn.type = 'button'; btn.className = 'seg-btn';
      btn.disabled = Boolean(m.downloading);
      btn.textContent = m.downloading ? '下载中，请稍候…' : (m.error ? '重试下载' : '下载');
      btn.style.opacity = m.downloading ? '0.6' : '1';
      btn.addEventListener('click', async () => {
        await invoke('download_model', { modelId: m.id }).catch((e) => showToast(String(e), true));
      });
      ctrl.appendChild(btn);
    }
    row.append(copy, ctrl); list.appendChild(row);
  }
  const srcList = $('model-source-list');
  if (srcList) {
    srcList.innerHTML = '';
    for (const src of snap?.model_sources || []) {
      const line = document.createElement('div'); line.className = 'setting-desc';
      line.style.cssText = 'display:flex;align-items:center;gap:8px;margin-top:4px';
      const label = document.createElement('span');
      label.textContent = src.is_official ? `${src.label} (官方源，置顶不可删)` : (src.label || src.url);
      label.style.cssText = 'flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap';
      label.title = src.url || src.label || '';
      line.appendChild(label);
      if (src.deletable) {
        const del = document.createElement('button'); del.type = 'button'; del.className = 'seg-btn'; del.textContent = '删除';
        del.addEventListener('click', async () => {
          await invoke('remove_model_source', { url: src.url }).catch((e) => showToast(String(e), true));
        });
        line.appendChild(del);
      }
      srcList.appendChild(line);
    }
  }
}
function renderZipList() {
  const list = $('zip-list'); if (!list) return;
  const items = state.zipPreview?.items || [];
  list.innerHTML = '';
  items.forEach((it, i) => {
    const row = document.createElement('div');
    row.className = 'zip-row' + (it.supported ? '' : ' unsupported');
    const chk = document.createElement('input');
    chk.type = 'checkbox'; chk.className = 'zip-check'; chk.dataset.idx = String(i);
    chk.checked = Boolean(it.supported); chk.disabled = !it.supported || state.zipImporting;
    chk.addEventListener('change', syncZipCount);
    const meta = document.createElement('span'); meta.className = 'modal-desc';
    const dur = typeof it.duration_s === 'number' && it.duration_s > 0 ? ` · ${it.duration_s.toFixed(1)}s` : '';
    meta.textContent = it.supported ? `${it.format}${dur}` : `${it.format} · 不支持：${it.reason || '未知原因'}`;
    const inp = document.createElement('input');
    inp.type = 'text'; inp.className = 'zip-name-input'; inp.dataset.idx = String(i);
    inp.value = it.suggested_name || ''; inp.disabled = !it.supported || state.zipImporting; inp.title = it.file_name;
    const res = document.createElement('span'); res.className = 'zip-result'; res.id = `zip-result-${i}`;
    if (it.rel_dir) {
      // ZIP 内子目录 → 导入后落在当前目录下的这个子文件夹里
      const tag = document.createElement('span');
      tag.className = 'zip-path-tag';
      tag.textContent = `${it.rel_dir}/`;
      tag.title = `将导入到子文件夹：${it.rel_dir}/`;
      row.append(chk, meta, tag, inp, res);
    } else {
      row.append(chk, meta, inp, res);
    }
    list.appendChild(row);
  });
  syncZipCount();
}
function syncZipCount() {
  const items = state.zipPreview?.items || [];
  const supported = items.filter((it) => it.supported).length;
  const checks = [...document.querySelectorAll('.zip-check')].filter((c) => !c.disabled);
  const checked = checks.filter((c) => c.checked).length;
  const all = $('zip-select-all'); const count = $('zip-count'); const btn = $('btn-zip-import');
  if (count) count.textContent = `已选 ${checked} / 共 ${items.length} 个 (可导入 ${supported} 个)`;
  if (all) {
    all.checked = supported > 0 && checked === supported;
    all.indeterminate = checked > 0 && checked < supported;
    all.disabled = supported === 0 || state.zipImporting;
  }
  if (btn) btn.disabled = checked === 0 || state.zipImporting;
}
function openZipModal(preview) {
  state.zipPreview = preview; state.zipImporting = false;
  $('zip-modal').classList.remove('hidden'); renderZipList();
}
function closeZipModal() {
  state.zipPreview = null; state.zipImporting = false;
  $('zip-modal').classList.add('hidden');
}
function renderSettings(snap, pack) {
  $('chk-monitor').checked = Boolean(snap.monitor_during_play);
  $('chk-done-beep').checked = Boolean(snap.play_done_beep);
  $('chk-done-toast').checked = Boolean(snap.play_done_toast);
  $('chk-auto-return').checked = Boolean(snap.auto_return_real_mic);
  $('chk-adapt').checked = Boolean(snap.wechat_adapt);
  $('chk-autofix').checked = Boolean(snap.auto_fix_cable_format);
  renderModels(snap);
  if (document.activeElement !== $('input-preroll')) {
    $('input-preroll').value = String(Math.round(snap.pre_roll_ms));
  }

  // 档位乐观显示：点下去立刻换高亮/数值，不等后台重适配
  if (state.presetPending) {
    const p = state.presetPending;
    const samePreset = (snap.loudness_preset || 'custom') === (p.preset || 'custom');
    const sameRms = p.rms == null || Math.abs(snap.target_rms_dbfs - p.rms) < 0.05;
    const samePeak = p.peak == null || Math.abs((snap.peak_ceiling_dbfs ?? -3) - p.peak) < 0.05;
    if (samePreset && sameRms && samePeak && !snap.applying_packs) state.presetPending = null;
  }
  const viewPreset = state.presetPending ? state.presetPending.preset : snap.loudness_preset;
  const viewRms = state.presetPending && state.presetPending.rms != null ? state.presetPending.rms : snap.target_rms_dbfs;
  const viewPeak = state.presetPending && state.presetPending.peak != null ? state.presetPending.peak : snap.peak_ceiling_dbfs;
  document.querySelectorAll('#rms-presets .seg-btn').forEach((btn) => {
    const active = viewPreset
      ? btn.dataset.preset === viewPreset
      : Math.abs(Number(btn.dataset.rms) - viewRms) < 0.6 && Math.abs(Number(btn.dataset.peak || -3) - (viewPeak ?? -3)) < 0.3;
    btn.classList.toggle('active', active);
  });
  const rmsSlider = $('rms-custom');
  const isNative = viewPreset === 'native';
  if (rmsSlider && document.activeElement !== rmsSlider) {
    rmsSlider.value = String(Math.round(viewRms));
  }
  const peakSlider = $('peak-custom');
  if (peakSlider && document.activeElement !== peakSlider) {
    peakSlider.value = String(viewPeak ?? -3);
  }
  for (const sl of [rmsSlider, peakSlider]) {
    if (sl) { sl.disabled = isNative; sl.style.opacity = isNative ? '0.4' : '1'; }
  }
  const nativeHint = $('rms-native-hint');
  if (nativeHint) nativeHint.style.display = isNative ? '' : 'none';
  const cfgWarn = $('config-source-warn');
  if (cfgWarn) {
    const ok = snap.config_source_ok !== false;
    cfgWarn.style.display = '';
    cfgWarn.style.color = ok ? '#2f9e44' : '#d97706';
    cfgWarn.style.fontWeight = ok ? '600' : '400';
    cfgWarn.textContent = ok ? '✓ 设置文件已确认' : '设置文件待确认，点任意档位保存一次即可';
  }
  const rmsCur = $('rms-current');
  if (rmsCur) {
    // 还没生效前不说「当前」：写「正在应用：<刚选的值>…」，完成才换成「当前：…」
    const pendingApply = Boolean(snap.applying_packs || state.presetPending);
    const prefix = pendingApply ? '正在应用：' : '当前：';
    if (isNative) {
      rmsCur.textContent = `${prefix}原生直推（未经适配，破音风险自担）${pendingApply ? '…' : ''}`;
    } else {
      const presetLabel = { steady: '稳妥档', clear: '清晰档', lively: '带劲档', loud: '响亮档' }[viewPreset] || '自定义';
      rmsCur.textContent = `${prefix}${viewRms} dBFS · 峰值封顶 ${viewPeak ?? -3} dBFS（${presetLabel}）${pendingApply ? '…' : ''}`;
    }
  }
  const rmsErr = $('rms-error');
  if (rmsErr) {
    rmsErr.textContent = state.loudnessError || '';
    rmsErr.style.display = state.loudnessError ? '' : 'none';
  }
  const curAiDev = snap.ai_device || 'gpu';
  document.querySelectorAll('#ai-device-presets .seg-btn').forEach((btn) => {
    btn.classList.toggle('active', btn.dataset.dev === curAiDev);
  });

  if (snap.last_play) {
    $('settings-latency').textContent =
      `首帧 ${snap.last_play.trigger_to_first_frame_ms.toFixed(0)} ms · 预计出声 ${snap.last_play.estimated_audible_onset_ms.toFixed(0)} ms · 欠载 ${snap.last_play.underflows}`;
  } else {
    $('settings-latency').textContent = '暂无播放记录';
  }
  $('settings-root').textContent = snap.data_root || '';
  $('settings-root').title = snap.data_root || '';

  // 快捷键行
  const hk = snap.hotkeys;
  const sig = `${state.capturingAction || ''}|${hk.play}|${hk.preview}|${hk.record}|${hk.prev_pack}|${hk.next_pack}|${hk.toggle_mode}|${hk.quit}`;
  if (sig !== state.hotkeySig) {
    state.hotkeySig = sig;
    const container = $('settings-hotkeys');
    container.innerHTML = '';
    HOTKEY_ROWS.forEach((row) => {
      const div = document.createElement('div');
      div.className = 'setting-row';
      const isCap = state.capturingAction === row.action;
      div.innerHTML = `
        <div class="setting-copy">
          <div class="setting-title">${row.title}</div>
          <div class="setting-desc">${row.desc}</div>
        </div>
        <button type="button" class="keycap${isCap ? ' capturing' : ''}">${isCap ? '按键…' : fmtCombo(hk[row.action])}</button>
      `;
      const btn = div.querySelector('button');
      btn.addEventListener('click', (e) => {
        e.stopPropagation();
        startCapture(row.action);
      });
      container.appendChild(div);
    });
  }

  // 专业响度表（仅设置页展示）
  $('settings-peak-text').textContent = pack ? `峰值 ${pack.peak_dbfs.toFixed(1)} dBFS` : '—';
  renderMeterSummary(pack, snap.target_rms_dbfs);
  if (state.inSettings) {
    drawMeter(pack?.rms_dbfs ?? null, pack?.orig_rms_dbfs ?? null, Boolean(pack?.adapted), snap.target_rms_dbfs);
  }
}

function toggleSettings(on) {
  state.inSettings = on;
  $('app').classList.toggle('in-settings', on);
  $('btn-settings').classList.toggle('active', on);
  $('btn-settings-icon').classList.toggle('hidden', on);
  $('btn-back-icon').classList.toggle('hidden', !on);
  $('btn-settings-label').textContent = on ? '返回' : '设置';
  if (!on && state.capturingAction) stopCapture();
  requestAnimationFrame(() => {
    if (on && state.snap) {
      const p = state.snap.packs[state.snap.pack_idx] || null;
      drawMeter(p?.rms_dbfs ?? null, p?.orig_rms_dbfs ?? null, Boolean(p?.adapted), state.snap.target_rms_dbfs);
    } else {
      drawWaveform();
    }
  });
}

// ============================================================ 快捷键录制
async function startCapture(action) {
  if (state.capturingAction === action) {
    await stopCapture();
    return;
  }
  state.capturingAction = action;
  await invoke('set_hotkeys_paused', { paused: true });
  if (state.snap) renderSettings(state.snap, state.snap.packs[state.snap.pack_idx] || null);
}

async function stopCapture() {
  if (!state.capturingAction) return;
  state.capturingAction = null;
  await invoke('set_hotkeys_paused', { paused: false });
  if (state.snap) renderSettings(state.snap, state.snap.packs[state.snap.pack_idx] || null);
}

window.addEventListener('click', () => {
  closeCtxMenu();
  if (state.capturingAction) stopCapture();
});

window.addEventListener('contextmenu', (e) => {
  // 禁用 WebView2 默认右键「另存为网页/检查」，避免误触弹出 html 保存框
  if (e.target.tagName !== 'INPUT') e.preventDefault();
});

window.addEventListener('keydown', async (e) => {
  // 拖动进度条过程中按 Esc：回到原处，等于没拖过
  if (e.key === 'Escape' && state.scrubbing) {
    e.preventDefault();
    cancelScrub();
    return;
  }
  if (state.capturingAction) {
    e.preventDefault();
    e.stopPropagation();
    const combo = comboFromKeyEvent(e);
    if (!combo) return;
    const act = state.capturingAction;
    if (combo === 'esc') {
      await stopCapture();
      showToast('已取消录制');
      return;
    }
    state.capturingAction = null;
    state.hotkeySig = '';
    try {
      await invoke('update_hotkey', { action: act, combo });
      await invoke('set_hotkeys_paused', { paused: false });
      showToast(`快捷键已更新：${fmtCombo(combo)}`);
    } catch (err) {
      await invoke('set_hotkeys_paused', { paused: false });
      if (state.snap) renderSettings(state.snap, state.snap.packs[state.snap.pack_idx] || null);
      showToast(String(err), true);
    }
    return;
  }

  // 如果正在重命名输入框里打字，放行普通按键
  if (state.renameTargetIdx != null && e.target.id === 'rename-input') {
    return;
  }

  // Esc 关闭右键菜单或删除确认弹框
  if (e.key === 'Escape' && state.ctxTargetIdx != null) {
    e.preventDefault();
    closeCtxMenu();
    return;
  }
  if (e.key === 'Escape' && state.deleteTargetIdx != null) {
    e.preventDefault();
    closeDeleteModal();
    return;
  }
  if (e.key === 'Escape' && confirmAction != null) {
    e.preventDefault();
    closeConfirm();
    return;
  }

  // 按 Delete 键快速删除当前选中的语音包（输入框聚焦时不触发）
  if (
    e.key === 'Delete' &&
    e.target.tagName !== 'INPUT' &&
    !state.inSettings &&
    !state.recording &&
    state.deleteTargetIdx == null &&
    state.snap?.packs?.length
  ) {
    e.preventDefault();
    openDeleteModal(state.snap.pack_idx);
    return;
  }

  // 屏蔽浏览器默认快捷键：Ctrl+S 改为真正的导出 WAV，屏蔽 Ctrl+P/U/R/F5
  const k = e.key.toLowerCase();
  if ((e.ctrlKey || e.metaKey) && k === 's') {
    e.preventDefault();
    exportCurrentWav();
    return;
  }
  if (((e.ctrlKey || e.metaKey) && ['p', 'u', 'r'].includes(k)) || k === 'f5') {
    e.preventDefault();
  }
}, true);

// ============================================================ 响度仪 Canvas（仅设置页）
function renderMeterSummary(pack, tgt) {
  const txtEl = $('meter-text');
  const badgeEl = $('meter-badge');
  if (!pack) {
    txtEl.textContent = '—';
    badgeEl.classList.add('hidden');
    return;
  }
  if (pack.rms_dbfs == null) {
    txtEl.textContent = '无有效语音';
    badgeEl.classList.add('hidden');
    return;
  }
  const r = pack.rms_dbfs;
  if (pack.adapted && pack.orig_rms_dbfs != null) {
    txtEl.textContent = `原 ${pack.orig_rms_dbfs.toFixed(1)} → 适配 ${r.toFixed(1)} dBFS`;
  } else {
    txtEl.textContent = `有效响度 ${r.toFixed(1)} dBFS`;
  }
  badgeEl.classList.remove('hidden');
  if (r > tgt + 3) {
    badgeEl.textContent = '可能破音';
    badgeEl.className = 'badge badge-amber';
  } else if (r < tgt - 3) {
    badgeEl.textContent = '偏轻';
    badgeEl.className = 'badge badge-amber';
  } else if (pack.adapted && pack.orig_rms_dbfs != null && pack.orig_rms_dbfs > tgt + 3) {
    badgeEl.textContent = '原包过响·已压低';
    badgeEl.className = 'badge badge-amber';
  } else if (pack.orig_rms_dbfs != null && pack.orig_rms_dbfs < tgt - 3) {
    badgeEl.textContent = '原包过轻·已提响';
    badgeEl.className = 'badge badge-green';
  } else {
    badgeEl.textContent = '响度适中';
    badgeEl.className = 'badge badge-green';
  }
}

function drawMeter(rms, origRms, adapted, tgt) {
  const canvas = $('meter-canvas');
  const dpr = window.devicePixelRatio || 1;
  const w = Math.max(canvas.clientWidth || 520, 220);
  const h = 44;
  if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
    canvas.width = Math.round(w * dpr);
    canvas.height = Math.round(h * dpr);
  }
  const ctx = canvas.getContext('2d');
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);

  const lo = -40, hi = 0;
  const x0 = 10, x1 = w - 10;
  const y0 = 18, trackH = 8;
  const xmap = (v) => x0 + (Math.min(Math.max(v, lo), hi) - lo) / (hi - lo) * (x1 - x0);

  roundRect(ctx, x0, y0, x1 - x0, trackH, 4, '#ebedf0');
  const bx0 = xmap(tgt - 3);
  const bx1 = xmap(tgt + 3);
  roundRect(ctx, bx0, y0, Math.max(bx1 - bx0, 2), trackH, 3, '#bbf7d0');
  const xt = xmap(tgt);
  ctx.fillStyle = '#10b981';
  ctx.fillRect(xt - 1, y0 - 2, 2, trackH + 4);
  ctx.font = '600 10px "Microsoft YaHei UI", system-ui, sans-serif';
  ctx.fillStyle = '#047857';
  ctx.textAlign = xt < x0 + 40 ? 'left' : xt > x1 - 40 ? 'right' : 'center';
  ctx.fillText(`目标 ${tgt}`, xt, 11);

  ctx.font = '10px "Microsoft YaHei UI", system-ui, sans-serif';
  for (const v of [-40, -30, -20, -10, 0]) {
    const xv = xmap(v);
    ctx.fillStyle = '#d1d5db';
    ctx.fillRect(xv - 0.5, y0 + trackH + 2, 1, 4);
    ctx.fillStyle = '#71717a';
    ctx.textAlign = v === -40 ? 'left' : v === 0 ? 'right' : 'center';
    ctx.fillText(String(v), xv, y0 + trackH + 15);
  }

  if (rms == null) return;
  const warn = rms > tgt + 3 || rms < tgt - 3;
  const xr = xmap(rms);
  roundRect(ctx, x0, y0 + 2.5, Math.max(xr - x0, 2), 3, 1.5, warn ? '#d97706' : '#10b981');

  if (adapted && origRms != null) {
    const xo = xmap(origRms);
    ctx.fillStyle = '#d97706';
    ctx.fillRect(xo - 1, y0 - 4, 2, trackH + 8);
  }
  roundRect(ctx, xr - 2.5, y0 - 4, 5, trackH + 8, 2.5, warn ? '#d97706' : '#18181b');
}

// ============================================================ 波形剪辑 Canvas（含播放进度扫线）
async function loadWaveform(idx) {
  const reqId = ++state.waveformReqSeq;
  try {
    const wf = await invoke('get_waveform', { index: idx });
    if (reqId !== state.waveformReqSeq) return;
    state.waveform = wf;
    state.trimStart = 0;
    state.trimEnd = wf.duration_s;
    syncTrimInputs();
    drawWaveform();
  } catch (e) {
    if (reqId !== state.waveformReqSeq) return;
    state.waveform = null;
    syncTrimInputs();
    drawWaveform();
  }
}

function syncTrimInputs() {
  $('input-start').value = state.trimStart.toFixed(2);
  $('input-end').value = state.trimEnd.toFixed(2);
  const dur = state.waveform?.duration_s || 0;
  $('trim-range-label').textContent = dur > 0
    ? `已选 ${(state.trimEnd - state.trimStart).toFixed(2)}s / 共 ${dur.toFixed(2)}s`
    : '—';
  const atFull = dur <= 0 || (state.trimStart <= 0.01 && Math.abs(dur - state.trimEnd) <= 0.01);
  $('btn-trim-reset').disabled = atFull;
}

function waveGeom(w) {
  return { x0: 14, x1: w - 14 };
}

function drawWaveform() {
  const canvas = $('wave-canvas');
  const dpr = window.devicePixelRatio || 1;
  const w = Math.max(canvas.clientWidth || 520, 220);
  const h = Math.max(canvas.clientHeight || 140, 100);
  if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
    canvas.width = Math.round(w * dpr);
    canvas.height = Math.round(h * dpr);
  }
  const ctx = canvas.getContext('2d');
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);

  roundRect(ctx, 0.5, 0.5, w - 1, h - 1, 9, '#f4f5f7', '#e4e6eb');

  const wf = state.waveform;
  if (!wf || !wf.duration_s || !wf.peaks?.length) {
    ctx.font = '12px "Microsoft YaHei UI", system-ui, sans-serif';
    ctx.fillStyle = '#71717a';
    ctx.textAlign = 'center';
    ctx.fillText('暂无波形数据', w / 2, h / 2 + 4);
    return;
  }

  const { x0, x1 } = waveGeom(w);
  const topY = 26;
  const botY = h - 26;
  const midY = (topY + botY) / 2;
  const halfH = Math.max((botY - topY) / 2 - 4, 10);
  const dur = wf.duration_s;
  const xOf = (t) => x0 + Math.min(Math.max(t / dur, 0), 1) * (x1 - x0);
  const xs = xOf(state.trimStart);
  const xe = xOf(state.trimEnd);

  if (xe > xs) {
    ctx.fillStyle = 'rgba(16, 185, 129, 0.11)';
    ctx.fillRect(xs, topY - 4, xe - xs, botY - topY + 8);
  }

  // 播放进度暗绿扫过遮罩
  if (state.playheadRatio != null) {
    const px = x0 + Math.min(Math.max(state.playheadRatio, 0), 1) * (x1 - x0);
    ctx.fillStyle = 'rgba(16, 185, 129, 0.18)';
    ctx.fillRect(x0, topY - 4, px - x0, botY - topY + 8);
  }

  ctx.fillStyle = '#e4e6eb';
  ctx.fillRect(x0, midY - 0.5, x1 - x0, 1);

  const span = x1 - x0;
  const step = 4.2;
  const cols = Math.floor(span / step);
  const peaks = wf.peaks;
  for (let i = 0; i < cols; i++) {
    const cx = x0 + i * step + 1.5;
    const t = (cx - x0) / span * dur;
    const idx0 = Math.min(Math.floor(t / dur * peaks.length), peaks.length - 1);
    const amp = Math.min(Math.max(peaks[idx0], 0), 1);
    const bh = Math.max(2, Math.pow(amp, 0.82) * halfH);
    const inside = t >= state.trimStart && t <= state.trimEnd;
    roundRect(ctx, cx - 1.1, midY - bh, 2.2, bh * 2, 1.1, inside ? '#10b981' : '#cbd5e1');
  }

  // 播放进度指针（深炭黑细竖线）
  if (state.playheadRatio != null) {
    const px = x0 + Math.min(Math.max(state.playheadRatio, 0), 1) * (x1 - x0);
    ctx.fillStyle = '#18181b';
    ctx.fillRect(px - 1, topY - 8, 2, botY - topY + 14);
    if (state.scrubbing) {
      // 拖动中在扫线上方显示秒数标签
      const lbl = `${(Math.min(Math.max(state.playheadRatio, 0), 1) * dur).toFixed(1)}s`;
      ctx.font = '600 10px "Microsoft YaHei UI", system-ui, sans-serif';
      const tw = ctx.measureText(lbl).width;
      const bx = Math.min(Math.max(px - tw / 2 - 5, x0), Math.max(x1 - tw - 10, x0));
      ctx.fillStyle = '#18181b';
      ctx.beginPath();
      ctx.roundRect(bx, 4, tw + 10, 16, 8);
      ctx.fill();
      ctx.fillStyle = '#ffffff';
      ctx.textAlign = 'left';
      ctx.textBaseline = 'middle';
      ctx.fillText(lbl, bx + 5, 12.5);
      ctx.textBaseline = 'alphabetic';
    }
  }

  const stepS = dur <= 3 ? 0.5 : dur <= 10 ? 1 : dur <= 25 ? 2 : 5;
  ctx.font = '10px "Microsoft YaHei UI", system-ui, sans-serif';
  for (let t = 0; t <= dur + 0.001; t += stepS) {
    const xv = xOf(t);
    ctx.fillStyle = '#cbd5e1';
    ctx.fillRect(xv - 0.5, botY + 4, 1, 4);
    ctx.fillStyle = '#71717a';
    ctx.textAlign = t === 0 ? 'left' : t >= dur - 0.05 ? 'right' : 'center';
    ctx.fillText(`${Number(t.toFixed(1))}s`, xv, h - 7);
  }

  const drawHandle = (xv, label, isStart) => {
    ctx.fillStyle = '#10b981';
    ctx.fillRect(xv - 1, topY - 6, 2, botY - topY + 12);
    ctx.beginPath();
    ctx.roundRect(xv - 4.5, midY - 10, 9, 20, 4.5);
    ctx.fillStyle = '#ffffff';
    ctx.fill();
    ctx.lineWidth = 2;
    ctx.strokeStyle = '#10b981';
    ctx.stroke();
    ctx.beginPath();
    ctx.arc(xv, topY - 7, 3.5, 0, Math.PI * 2);
    ctx.fillStyle = '#10b981';
    ctx.fill();
    ctx.font = '700 10px "Microsoft YaHei UI", system-ui, sans-serif';
    ctx.fillStyle = '#047857';
    if (Math.abs(xe - xs) < 52) {
      ctx.textAlign = isStart ? 'right' : 'left';
      ctx.fillText(label, isStart ? xv - 6 : xv + 6, topY - 11);
    } else {
      ctx.textAlign = xv < x0 + 22 ? 'left' : xv > x1 - 22 ? 'right' : 'center';
      ctx.fillText(label, xv, topY - 12);
    }
  };
  drawHandle(xs, `${state.trimStart.toFixed(2)}s`, true);
  drawHandle(xe, `${state.trimEnd.toFixed(2)}s`, false);
}

function roundRect(ctx, x, y, w, h, r, fill, stroke = null) {
  ctx.beginPath();
  ctx.roundRect(x, y, w, h, r);
  ctx.fillStyle = fill;
  ctx.fill();
  if (stroke) {
    ctx.strokeStyle = stroke;
    ctx.lineWidth = 1;
    ctx.stroke();
  }
}

const waveCanvas = $('wave-canvas');
function pointerToTime(e) {
  const rect = waveCanvas.getBoundingClientRect();
  const { x0, x1 } = waveGeom(rect.width);
  const dur = state.waveform?.duration_s || 0;
  if (dur <= 0) return 0;
  const ratio = Math.min(Math.max((e.clientX - rect.left - x0) / (x1 - x0), 0), 1);
  return ratio * dur;
}

waveCanvas.addEventListener('pointerdown', (e) => {
  if (!state.waveform) return;
  const t = pointerToTime(e);
  state.dragging = Math.abs(t - state.trimStart) <= Math.abs(t - state.trimEnd) ? 'start' : 'end';
  waveCanvas.setPointerCapture(e.pointerId);
  applyDrag(t);
});

waveCanvas.addEventListener('pointermove', (e) => {
  if (!state.dragging || !state.waveform) return;
  applyDrag(pointerToTime(e));
});

waveCanvas.addEventListener('pointerup', () => {
  state.dragging = null;
});

function applyDrag(t) {
  if (state.dragging === 'start') {
    state.trimStart = Math.min(t, state.trimEnd - 0.1);
  } else {
    state.trimEnd = Math.max(t, state.trimStart + 0.1);
  }
  state.trimStart = Math.max(0, state.trimStart);
  state.trimEnd = Math.min(state.waveform.duration_s, state.trimEnd);
  syncTrimInputs();
  drawWaveform();
}

function applyInputs() {
  if (!state.waveform) return;
  const dur = state.waveform.duration_s;
  let a = parseFloat($('input-start').value);
  let b = parseFloat($('input-end').value);
  if (Number.isNaN(a) || Number.isNaN(b)) {
    syncTrimInputs();
    return;
  }
  a = Math.min(Math.max(a, 0), dur);
  b = Math.min(Math.max(b, 0), dur);
  if (b - a < 0.1) {
    showToast('选区至少需要 0.1 秒', true);
    syncTrimInputs();
    return;
  }
  state.trimStart = a;
  state.trimEnd = b;
  syncTrimInputs();
  drawWaveform();
}

// ============================================================ 事件绑定
$('input-start').addEventListener('change', applyInputs);
$('input-end').addEventListener('change', applyInputs);
for (const id of ['input-start', 'input-end']) {
  $(id).addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      applyInputs();
      e.target.blur();
    }
  });
}

$('btn-settings').addEventListener('click', () => toggleSettings(!state.inSettings));
$('btn-mode').addEventListener('click', () => invoke('toggle_mode'));
$('btn-prev').addEventListener('click', () => invoke('step_pack', { delta: -1 }));
$('btn-next').addEventListener('click', () => invoke('step_pack', { delta: 1 }));
$('btn-play').addEventListener('click', () => invoke('play_current'));
$('btn-play-stop').addEventListener('click', (e) => {
  e.stopPropagation();
  invoke('stop_playback');
});

// 底部进度条支持点击或拖动任意位置实时跳转播放（同步耳返）
const progressStrip = $('progress-strip');
function ratioFromProgressEvent(e) {
  const rect = progressStrip.getBoundingClientRect();
  if (rect.width <= 0) return 0;
  return Math.min(Math.max((e.clientX - rect.left) / rect.width, 0), 0.995);
}

// 拖动期间：先暂停声音，只让进度条/波形跟着鼠标走；松手才真正跳转继续播
function currentPlayRatio() {
  if (!(state.playStartedAt && state.playTotalMs > 0)) return 0;
  const el = Math.min(Math.max(performance.now() - state.playStartedAt, 0), state.playTotalMs);
  return el / state.playTotalMs;
}

// 进入拖动：先静音停住声音（不动位置），只让进度条/波形跟着指针走
function beginScrub(ratio) {
  if (state.scrubbing) return;
  state.scrubOriginRatio = currentPlayRatio();
  state.scrubRatio = ratio != null ? ratio : state.scrubOriginRatio;
  state.scrubbing = true;
  state.scrubSettling = false;
  invoke('set_playback_paused', { paused: true }).catch(() => {});
  updateProgressUI();
}

async function applyScrubResult(r, settle) {
  clearTimeout(state.scrubKeyTimer);
  state.scrubbing = false;
  state.scrubRatio = null;
  state.scrubOriginRatio = null;
  if (state.playStartedAt && state.playTotalMs > 0) {
    state.playStartedAt = performance.now() - r * state.playTotalMs;
    state.scrubSettling = settle;
    if (settle) setTimeout(() => { state.scrubSettling = false; updateProgressUI(); }, 150);
    try {
      await invoke('seek_playback', { ratio: r });
    } catch (_) { /* 播放已停则忽略 */ }
    try {
      await invoke('set_playback_paused', { paused: false });
    } catch (_) { /* ignore */ }
  } else {
    invoke('set_playback_paused', { paused: false }).catch(() => {});
  }
  updateProgressUI();
}

// 松手/回车：跳到落点，原来在播就从落点接着放
function commitScrub() {
  if (!state.scrubbing) return;
  const r = state.scrubRatio != null ? state.scrubRatio : (state.scrubOriginRatio ?? 0);
  return applyScrubResult(r, true);
}

// Esc / 拖出窗口外松手：回到原处，等于没拖过
function cancelScrub() {
  if (!state.scrubbing) return;
  const r = state.scrubOriginRatio != null ? state.scrubOriginRatio : 0;
  return applyScrubResult(r, false);
}

progressStrip.addEventListener('pointerdown', (e) => {
  if (state.recording) return;
  if (e.target.closest('button')) return;
  if (!state.snap?.packs?.length) return;
  const r = ratioFromProgressEvent(e);
  if (state.playStartedAt && state.playTotalMs > 0) {
    progressStrip.setPointerCapture(e.pointerId);
    beginScrub(r);
  } else if (state.snap?.cable_ready) {
    // 空闲时点击进度条任意位置，直接从该位置开始播放（老行为不变）
    state.pendingSeekRatio = r;
    invoke('play_from_ratio', { ratio: r });
  }
});

progressStrip.addEventListener('pointermove', (e) => {
  if (!state.scrubbing) return;
  state.scrubRatio = ratioFromProgressEvent(e);
  updateProgressUI();
});

progressStrip.addEventListener('pointerup', (e) => {
  if (!state.scrubbing) return;
  // 松手在进度条外（含拖出窗口）按原处处理
  const rect = progressStrip.getBoundingClientRect();
  if (e.clientX < rect.left || e.clientX > rect.right) {
    cancelScrub();
  } else {
    state.scrubRatio = ratioFromProgressEvent(e);
    commitScrub();
  }
});
progressStrip.addEventListener('pointercancel', () => { cancelScrub(); });

// 键盘可达性：聚焦后 ←/→ ±1s，Shift ±5s；同样先静音，停键 450ms 后落到落点
progressStrip.addEventListener('keydown', (e) => {
  if (state.recording) return;
  if (!(state.playStartedAt && state.playTotalMs > 0)) return;
  if (e.key === 'Enter' && state.scrubbing) {
    e.preventDefault();
    commitScrub();
    return;
  }
  if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
  e.preventDefault();
  if (!state.scrubbing) beginScrub(currentPlayRatio());
  const stepS = e.shiftKey ? 5 : 1;
  const delta = (e.key === 'ArrowRight' ? stepS : -stepS) / (state.playTotalMs / 1000);
  state.scrubRatio = Math.min(Math.max((state.scrubRatio ?? 0) + delta, 0), 0.995);
  updateProgressUI();
  clearTimeout(state.scrubKeyTimer);
  state.scrubKeyTimer = setTimeout(() => { commitScrub(); }, 450);
});
// ── 文件夹菜单（右键 / ⋯ 同一个）：打开 / 重命名… / 删除 ──
let folderCtxTarget = null; // { d, row, btn }
function openFolderCtxMenu(x, y, d, row, btn) {
  closeFolderCtxMenu(false);
  folderCtxTarget = { d, row, btn };
  btn?.setAttribute('aria-expanded', 'true');
  const menu = $('folder-ctx-menu');
  menu.classList.remove('hidden');
  const mw = menu.offsetWidth || 152;
  const mh = menu.offsetHeight || 120;
  const left = Math.min(x, window.innerWidth - mw - 8);
  const top = Math.min(y, window.innerHeight - mh - 8);
  menu.style.left = `${Math.max(8, left)}px`;
  menu.style.top = `${Math.max(8, top)}px`;
  menu.querySelector('[data-act="open"]')?.focus();
}
function closeFolderCtxMenu(refocus) {
  const t = folderCtxTarget;
  folderCtxTarget = null;
  if (t?.btn) t.btn.removeAttribute('aria-expanded');
  $('folder-ctx-menu')?.classList.add('hidden');
  if (refocus && t?.btn) t.btn.focus();
}
$('folder-ctx-menu')?.addEventListener('click', async (e) => {
  const btn = e.target.closest('.ctx-item');
  if (!btn || !folderCtxTarget) return;
  const { d, row } = folderCtxTarget;
  const act = btn.dataset.act;
  closeFolderCtxMenu(false);
  if (act === 'open') {
    invoke('set_dir', { dir: d.path }).catch((err) => showToast(String(err), true));
  } else if (act === 'rename') {
    beginRenameDir(row, d);
  } else if (act === 'delete') {
    confirmDeleteDir(d);
  }
});
$('folder-ctx-menu')?.addEventListener('keydown', (e) => {
  if (!folderCtxTarget) return;
  const items = [...$('folder-ctx-menu').querySelectorAll('.ctx-item')];
  const i = items.indexOf(document.activeElement);
  if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault();
    const next = e.key === 'ArrowDown' ? (i + 1) % items.length : (i - 1 + items.length) % items.length;
    items[next]?.focus();
  }
});
document.addEventListener('click', (e) => {
  if (folderCtxTarget && !e.target.closest('#folder-ctx-menu') && !e.target.closest('[data-act="menu"]')) {
    closeFolderCtxMenu(false);
  }
});
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && folderCtxTarget) {
    e.preventDefault();
    closeFolderCtxMenu(true);
  }
});
window.addEventListener('resize', () => closeFolderCtxMenu(false));
window.addEventListener('scroll', () => closeFolderCtxMenu(false), true);
window.addEventListener('blur', () => closeFolderCtxMenu(false));

// ── 通用确认弹框（文件夹删除两段确认用）──
let confirmAction = null;
function openConfirm({ title, desc, okText, onOk }) {
  $('confirm-title').textContent = title;
  $('confirm-desc').textContent = desc;
  const ok = $('btn-confirm-ok');
  ok.textContent = okText || '确定';
  ok.classList.add('danger-btn');
  confirmAction = onOk;
  $('confirm-modal').classList.remove('hidden');
}
function closeConfirm() {
  confirmAction = null;
  $('confirm-modal').classList.add('hidden');
}
$('btn-confirm-cancel')?.addEventListener('click', closeConfirm);
$('btn-confirm-ok')?.addEventListener('click', async () => {
  const fn = confirmAction;
  if (!fn) { closeConfirm(); return; }
  const okBtn = $('btn-confirm-ok');
  const prevText = okBtn.textContent;
  okBtn.disabled = true;
  okBtn.textContent = '删除中…';
  try {
    await fn();
  } finally {
    // 第一步的 onOk 会开第二步确认框并替换 confirmAction，此时别关掉它
    if (confirmAction === fn) closeConfirm();
    okBtn.disabled = false;
    okBtn.textContent = prevText;
  }
});

// ── 文件夹行内重命名：就地换输入框（复用新建文件夹的校验文案）──
let renamingDirPath = null;
function dirNameError(code, raw) {
  if (!raw) return '名字不能为空';
  if (/[\\/:*?"<>|]/.test(raw)) return '名字不能有这些字符';
  if (raw.startsWith('.')) return '名字不能以 . 开头';
  if ([...raw].length > 60) return '名字太长了';
  return NEW_FOLDER_ERR_MSG[code] || code;
}
function beginRenameDir(row, d) {
  if (state.creatingFolder) closeNewFolderEditor(false);
  // 先恢复上一个正在改名的行
  document.querySelectorAll('.pack-folder .folder-rename-input').forEach((inp) => {
    const r = inp.closest('.pack-folder');
    if (r) r.querySelector('.folder-rename-wrap')?.remove();
    const nameEl = r?.querySelector('.pack-folder-name');
    const cntEl = r?.querySelector('.pack-folder-count');
    if (nameEl) nameEl.style.display = '';
    if (cntEl) cntEl.style.display = '';
  });
  renamingDirPath = d.path;
  const nameEl = row.querySelector('.pack-folder-name');
  const countEl = row.querySelector('.pack-folder-count');
  if (nameEl) nameEl.style.display = 'none';
  if (countEl) countEl.style.display = 'none';
  const wrap = document.createElement('span');
  wrap.className = 'folder-rename-wrap';
  wrap.style.cssText = 'flex:1;min-width:0;display:flex;flex-direction:column;gap:2px';
  wrap.innerHTML = `
    <input class="folder-rename-input" type="text" spellcheck="false" aria-label="新的文件夹名称" />
    <span class="folder-rename-err" role="alert"></span>`;
  const inp = wrap.querySelector('.folder-rename-input');
  const errEl = wrap.querySelector('.folder-rename-err');
  inp.value = d.name;
  nameEl?.parentNode?.insertBefore(wrap, nameEl.nextSibling);
  inp.focus();
  inp.select();
  inp.addEventListener('input', () => {
    errEl.textContent = '';
    inp.classList.remove('invalid');
  });
  const cancel = () => {
    if (renamingDirPath !== d.path) return;
    renamingDirPath = null;
    wrap.remove();
    if (nameEl) nameEl.style.display = '';
    if (countEl) countEl.style.display = '';
  };
  inp.addEventListener('keydown', async (e) => {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      cancel();
      return;
    }
    if (e.key !== 'Enter') return;
    e.preventDefault();
    const raw = inp.value.trim();
    const localErr = dirNameError('', raw);
    if (raw && raw !== d.name && localErr === '') {
      // 本地先判通过才调后端
    } else if (localErr) {
      errEl.textContent = localErr;
      inp.classList.add('invalid');
      inp.focus();
      return;
    }
    if (raw === d.name) { cancel(); return; }
    try {
      const created = await invoke('rename_dir', { relPath: d.path, newName: raw });
      renamingDirPath = null;
      // 按自然序落位 + 闪 600ms（listSig 含 flash 标记会重绘并滚到可见）
      const parent = d.path.includes('/') ? d.path.slice(0, d.path.lastIndexOf('/')) : '';
      state.newDirFlashPath = parent ? `${parent}/${created}` : created;
      state.newDirFlashBase = parent;
      state.newDirFlash = true;
      state.packListSig = '';
      if (state.snap) renderSnapshot(state.snap);
      clearTimeout(state.newDirFlashTimer);
      state.newDirFlashTimer = setTimeout(() => {
        state.newDirFlash = false;
        state.packListSig = '';
        if (state.snap) renderSnapshot(state.snap);
      }, 600);
      showToast(`已重命名文件夹为「${created}」`);
    } catch (err) {
      errEl.textContent = dirNameError(String(err), raw);
      inp.classList.add('invalid');
      inp.focus();
    }
  });
  inp.addEventListener('blur', () => setTimeout(cancel, 120));
}

// ── 删除文件夹：真空一次确认；非空两步（后端递归计数，移入回收站）──
async function deleteDirNow(d) {
  const okBtn = $('btn-confirm-ok');
  try {
    await invoke('delete_dir', { relPath: d.path });
    showToast(`已删除文件夹「${d.name}」（已移到回收站）`);
  } catch (e) {
    showToast(String(e), true);
  } finally {
    if (okBtn) { okBtn.disabled = false; }
  }
}
async function confirmDeleteDir(d) {
  let stats;
  try {
    stats = await invoke('dir_stats', { relPath: d.path });
  } catch (e) {
    showToast(String(e), true);
    return;
  }
  const packs = stats?.packs ?? 0;
  const subs = stats?.subdirs ?? 0;
  if (packs === 0 && subs === 0) {
    openConfirm({
      title: '删除文件夹？',
      desc: `确定删除「${d.name}」吗？里面没有任何文件。`,
      okText: '删除',
      onOk: () => deleteDirNow(d),
    });
    return;
  }
  const parts = [];
  if (packs) parts.push(`${packs} 个语音包`);
  if (subs) parts.push(`${subs} 个子文件夹`);
  const totalLine = parts.join('、');
  openConfirm({
    title: '删除文件夹？',
    desc: `「${d.name}」里有 ${totalLine}。`,
    okText: '继续',
    onOk: () => {
      const desc2 = packs > 0
        ? `「${d.name}」里的 ${totalLine} 都会被移到回收站，可在回收站找回。`
        : `「${d.name}」里没有语音包，但有 ${subs} 个子文件夹，都会被移到回收站，可在回收站找回。`;
      openConfirm({
        title: '确定要删除整个文件夹？',
        desc: desc2,
        okText: '仍要删除',
        onOk: async () => {
          const okBtn = $('btn-confirm-ok');
          // openConfirm 已关框；deleteDirNow 里再取按钮是旧引用，这里直接置灰由其 finally 恢复
          await deleteDirNow(d);
        },
      });
    },
  });
}

// ── 新建文件夹：列表文件夹区最上方就地输入（Enter 确认 / Esc 或点别处取消）──
function setNewFolderError(msg) {
  state.newFolderError = msg || '';
  const el = $('new-folder-error');
  if (el) el.textContent = state.newFolderError;
  // 有错时输入框边框变红；清错时恢复
  const inp = $('new-folder-input');
  if (inp) inp.classList.toggle('invalid', Boolean(state.newFolderError));
}
function attachNewFolderEditor(focus) {
  const listEl = $('pack-list');
  if (!listEl) return;
  const existing = $('new-folder-row');
  if (existing) {
    if (focus) {
      const inp0 = $('new-folder-input');
      if (inp0) { inp0.focus(); inp0.select(); }
    }
    return;
  }
  const wrap = document.createElement('div');
  wrap.id = 'new-folder-row';
  wrap.className = 'new-folder-row';
  wrap.innerHTML = `
    <div class="pack-folder pack-folder-editing">
      <span class="pack-folder-icon">📁</span>
      <input id="new-folder-input" class="new-folder-input" type="text" spellcheck="false" aria-label="新文件夹名称" />
    </div>
    <div id="new-folder-error" class="new-folder-error" role="alert"></div>`;
  listEl.insertBefore(wrap, listEl.firstChild);
  const inp = wrap.querySelector('#new-folder-input');
  inp.value = state.newFolderName;
  inp.addEventListener('input', () => {
    state.newFolderName = inp.value;
    if (state.newFolderError) setNewFolderError('');
  });
  inp.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      submitNewFolder();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      closeNewFolderEditor(true); // Esc 取消：焦点回「新建文件夹」按钮
    }
  });
  setNewFolderError(state.newFolderError);
  if (focus) {
    inp.focus();
    inp.select();
  }
}
function openNewFolderEditor() {
  if (state.recording) return;
  state.creatingFolder = true;
  state.creatingFolderBase = state.snap?.cur_dir || '';
  state.newFolderName = '新建文件夹';
  state.newFolderError = '';
  const listEl = $('pack-list');
  if (listEl) listEl.scrollTop = 0;
  attachNewFolderEditor(true);
}
function closeNewFolderEditor(refocus) {
  state.creatingFolder = false;
  state.creatingFolderBase = '';
  state.newFolderName = '';
  state.newFolderError = '';
  const row = $('new-folder-row');
  if (row) row.remove();
  if (refocus) $('btn-new-folder')?.focus();
}
const NEW_FOLDER_ERR_MSG = {
  name_empty: '名字不能为空',
  name_bad_chars: '名字不能有这些字符',
  name_dot: '名字不能以 . 开头',
  name_too_long: '名字太长了',
  name_exists: '这里已经有同名的了',
};
async function submitNewFolder() {
  const raw = (state.newFolderName || '').trim();
  // 前端先按规格顺序判一遍：错误红字留在行下、输入内容保留、焦点留在框里
  if (!raw) { setNewFolderError('名字不能为空'); return; }
  if (/[\\/:*?"<>|]/.test(raw)) { setNewFolderError('名字不能有这些字符'); return; }
  if (raw.startsWith('.')) { setNewFolderError('名字不能以 . 开头'); return; }
  if ([...raw].length > 60) { setNewFolderError('名字太长了'); return; }
  const curDir = state.snap?.cur_dir || '';
  try {
    const created = await invoke('create_dir', { name: raw });
    closeNewFolderEditor(false);
    // 建成：按自然序落进列表，行闪 600ms 并滚到可见（不置顶、不自动进去、不改选中包）
    state.newDirFlashPath = curDir ? `${curDir}/${created}` : created;
    state.newDirFlashBase = curDir;
    state.newDirFlash = true;
    state.packListSig = '';
    if (state.snap) renderSnapshot(state.snap);
    clearTimeout(state.newDirFlashTimer);
    state.newDirFlashTimer = setTimeout(() => {
      state.newDirFlash = false;
      state.packListSig = '';
      if (state.snap) renderSnapshot(state.snap);
    }, 600);
  } catch (err) {
    const code = String(err);
    setNewFolderError(NEW_FOLDER_ERR_MSG[code] || code);
    const inp = $('new-folder-input');
    if (inp) inp.focus();
  }
}
$('btn-new-folder')?.addEventListener('click', (e) => {
  e.stopPropagation();
  if (state.creatingFolder) {
    const inp = $('new-folder-input');
    if (inp) inp.focus();
    return;
  }
  openNewFolderEditor();
});
document.addEventListener('click', (e) => {
  if (!state.creatingFolder) return;
  if (e.target.closest('#new-folder-row') || e.target.closest('#btn-new-folder')) return;
  closeNewFolderEditor(false);
});

$('btn-refresh').addEventListener('click', async () => {
  await invoke('refresh_packs');
  showToast('已刷新语音包列表');
});
async function toggleRecord() {
  if (state.recording) {
    await stopAndSaveRecord();
    return;
  }
  try {
    const dev = await invoke('start_loopback_record');
    state.recording = true;
    state.recElapsedS = 0;
    state.recLevel = 0;
    state.recDevice = dev;
    updateProgressUI();
    showToast(`开始内录系统声音（${dev || '默认输出'}）`);
  } catch (e) {
    showToast(`启动内录失败：${e}`, true);
  }
}

async function stopAndSaveRecord() {
  try {
    const saved = await invoke('stop_loopback_record');
    state.recording = false;
    state.recLevel = 0;
    updateProgressUI();
    if (saved && saved.name != null) {
      openRenameModal(saved.index, saved.name, '内录完成，取个好记的名字', `已保存 ${saved.duration_s.toFixed(2)}s，可直接重命名或保留默认名`);
    }
  } catch (e) {
    state.recording = false;
    state.recLevel = 0;
    updateProgressUI();
    showToast(String(e), true);
  }
}

async function exportCurrentWav() {
  const snap = state.snap;
  if (!snap || !snap.packs.length) return;
  try {
    const path = await invoke('export_pack_wav', {
      index: snap.pack_idx,
      startS: state.waveform ? state.trimStart : null,
      endS: state.waveform ? state.trimEnd : null,
    });
    if (path) showToast(`已导出音频：${path.split(/[\\/]/).pop()}`);
  } catch (e) {
    showToast(`导出失败：${e}`, true);
  }
}

function openRenameModal(index, curName, title = '重命名语音包', desc = '取个好记的名字，方便查找和发送') {
  state.renameTargetIdx = index;
  invoke('set_hotkeys_paused', { paused: true });
  $('rename-modal-title').textContent = title;
  $('rename-modal-desc').textContent = desc;
  const inp = $('rename-input');
  inp.value = curName || '';
  $('rename-modal').classList.remove('hidden');
  setTimeout(() => {
    inp.focus();
    inp.select();
  }, 30);
}

function closeRenameModal() {
  state.renameTargetIdx = null;
  invoke('set_hotkeys_paused', { paused: false });
  $('rename-modal').classList.add('hidden');
}

async function submitRename() {
  const idx = state.renameTargetIdx;
  if (idx == null) return;
  const name = $('rename-input').value.trim();
  if (!name) {
    showToast('名称不能为空', true);
    return;
  }
  try {
    const finalName = await invoke('rename_pack', { index: idx, newName: name });
    closeRenameModal();
    showToast(`已重命名为：${finalName}`);
  } catch (e) {
    showToast(String(e), true);
  }
}

function openDeleteModal(targetIdx = null) {
  const snap = state.snap;
  const idx = targetIdx != null ? targetIdx : snap?.pack_idx;
  const pack = snap?.packs[idx];
  if (!pack) return;
  state.deleteTargetIdx = idx;
  $('delete-modal-desc').textContent = `确定删除「${pack.name}」吗？将同时清理源文件和适配缓存。`;
  $('delete-modal').classList.remove('hidden');
}

function closeDeleteModal() {
  state.deleteTargetIdx = null;
  $('delete-modal').classList.add('hidden');
}

async function confirmDelete() {
  const idx = state.deleteTargetIdx;
  if (idx == null) return;
  try {
    await invoke('delete_pack', { index: idx });
    closeDeleteModal();
    showToast('已删除语音包');
  } catch (e) {
    showToast(String(e), true);
  }
}

function openCtxMenu(x, y, idx) {
  state.ctxTargetIdx = idx;
  const showVocals = modelReady(state.snap, 'kim_vocal');
  const showDereverb = modelReady(state.snap, 'uvr_dereverb');
  if ($('ctx-vocals')) $('ctx-vocals').classList.toggle('hidden', !showVocals);
  if ($('ctx-dereverb')) $('ctx-dereverb').classList.toggle('hidden', !showDereverb);
  if ($('ctx-ai-sep')) $('ctx-ai-sep').classList.toggle('hidden', !(showVocals || showDereverb));
  const menu = $('ctx-menu');
  menu.classList.remove('hidden');
  const mw = menu.offsetWidth || 152;
  const mh = menu.offsetHeight || 180;
  const left = Math.min(x, window.innerWidth - mw - 8);
  const top = Math.min(y, window.innerHeight - mh - 8);
  menu.style.left = `${Math.max(8, left)}px`;
  menu.style.top = `${Math.max(8, top)}px`;
}

function closeCtxMenu() {
  state.ctxTargetIdx = null;
  $('ctx-menu').classList.add('hidden');
}

$('ctx-menu').addEventListener('click', (e) => {
  const btn = e.target.closest('.ctx-item');
  if (!btn) return;
  const act = btn.dataset.act;
  const idx = state.ctxTargetIdx;
  closeCtxMenu();
  if (idx == null || !state.snap) return;
  const pack = state.snap.packs[idx];
  if (!pack) return;
  if (act === 'preview') invoke('toggle_preview');
  else if (act === 'vocals') {
    if (state.dereverbing) {
      showToast('正在执行 AI 音频处理，请稍候…', true);
      return;
    }
    invoke('extract_vocals_pack', { index: idx }).catch((err) => showToast(String(err), true));
  }
  else if (act === 'dereverb') {
    if (state.dereverbing) {
      showToast('正在执行 AI 音频处理，请稍候…', true);
      return;
    }
    invoke('dereverb_pack', { index: idx }).catch((err) => showToast(String(err), true));
  }
  else if (act === 'play') invoke('play_current');
  else if (act === 'rename') openRenameModal(idx, pack.name);
  else if (act === 'export') exportCurrentWav();
  else if (act === 'delete') openDeleteModal(idx);
});

$('hero-name').addEventListener('contextmenu', (e) => {
  const snap = state.snap;
  if (!snap || !snap.packs.length) return;
  e.preventDefault();
  e.stopPropagation();
  openCtxMenu(e.clientX, e.clientY, snap.pack_idx);
});

$('btn-rename-cancel').addEventListener('click', closeRenameModal);
$('btn-rename-ok').addEventListener('click', submitRename);
$('rename-input').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') submitRename();
  else if (e.key === 'Escape') closeRenameModal();
});
$('btn-delete-cancel').addEventListener('click', closeDeleteModal);
$('btn-delete-ok').addEventListener('click', confirmDelete);
$('btn-export-wav').addEventListener('click', exportCurrentWav);

async function cancelRecord() {
  await invoke('cancel_loopback_record');
  state.recording = false;
  state.recLevel = 0;
  updateProgressUI();
  showToast('已取消本次内录');
}

$('btn-record').addEventListener('click', toggleRecord);
$('btn-rec-stop').addEventListener('click', stopAndSaveRecord);
$('btn-rec-cancel').addEventListener('click', cancelRecord);

// ── 「+ 导入」二级菜单：音频文件 / ZIP 压缩包（向上展开，点外部/Esc 关闭，↑↓ 选择、Enter 触发）──
const importMenu = $('import-menu');
const btnImport = $('btn-import');
let importMenuOpen = false;
function setImportMenu(open) {
  if (!importMenu) return;
  importMenuOpen = open;
  importMenu.classList.toggle('hidden', !open);
  btnImport.setAttribute('aria-expanded', String(open));
  if (open) {
    const first = importMenu.querySelector('.import-menu-item');
    if (first) setTimeout(() => first.focus(), 0);
  }
}
btnImport?.addEventListener('click', (e) => {
  e.stopPropagation();
  if (state.recording) return;
  setImportMenu(!importMenuOpen);
});
document.addEventListener('click', (e) => {
  if (importMenuOpen && !e.target.closest('.import-menu-wrap')) setImportMenu(false);
});
document.addEventListener('keydown', (e) => {
  if (!importMenuOpen) return;
  if (e.key === 'Escape') {
    e.preventDefault();
    setImportMenu(false);
    btnImport?.focus();
    return;
  }
  if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault();
    const items = [...importMenu.querySelectorAll('.import-menu-item')];
    const i = items.indexOf(document.activeElement);
    const next = e.key === 'ArrowDown' ? (i + 1) % items.length : (i - 1 + items.length) % items.length;
    items[next]?.focus();
  }
});
async function runImportAudio() {
  setImportMenu(false);
  try {
    const added = await invoke('import_packs');
    if (added && added.length) showToast(`已导入 ${added.length} 个到「${dirLabel(state.snap?.cur_dir || '')}」`);
  } catch (e) {
    showToast(`导入失败：${e}`, true);
  }
}
async function runImportZip() {
  setImportMenu(false);
  try {
    const preview = await invoke('preview_zip_import');
    if (!preview) return;
    if (!preview.items?.length) { showToast('ZIP 里没有可导入的音频'); return; }
    openZipModal(preview);
  } catch (e) { showToast(String(e), true); }
}
importMenu?.querySelectorAll('.import-menu-item').forEach((it) => {
  it.addEventListener('click', () => {
    if (it.dataset.action === 'audio') runImportAudio();
    else if (it.dataset.action === 'zip') runImportZip();
    else setImportMenu(false);
  });
});
$('btn-dir-up')?.addEventListener('click', () => invoke('dir_up').catch((e) => showToast(String(e), true)));
$('btn-trim-preview').addEventListener('click', async () => {
  try {
    await invoke('preview_slice', { startS: state.trimStart, endS: state.trimEnd });
  } catch (e) {
    showToast(String(e), true);
  }
});
$('btn-trim-reset').addEventListener('click', () => {
  if (!state.waveform) return;
  state.trimStart = 0;
  state.trimEnd = state.waveform.duration_s;
  syncTrimInputs();
  drawWaveform();
});
$('btn-trim-save').addEventListener('click', async () => {
  try {
    const name = await invoke('save_trim', { startS: state.trimStart, endS: state.trimEnd });
    showToast(`已另存为 ${name}`);
  } catch (e) {
    showToast(String(e), true);
  }
});

// 设置项保存
$('chk-monitor').addEventListener('change', async (e) => {
  await invoke('update_audio_settings', { monitorDuringPlay: e.target.checked });
  showToast(e.target.checked ? '已开启播放时耳返' : '已关闭播放时耳返');
});
$('chk-done-toast').addEventListener('change', async (e) => {
  await invoke('update_audio_settings', { playDoneToast: e.target.checked });
  showToast(e.target.checked ? '已开启桌面右下角通知' : '已关闭桌面右下角通知');
});
$('btn-test-toast').addEventListener('click', () => invoke('test_done_toast'));
$('chk-done-beep').addEventListener('change', async (e) => {
  await invoke('update_audio_settings', { playDoneBeep: e.target.checked });
  showToast(e.target.checked ? '已开启播完提示音' : '已关闭播完提示音');
});
$('btn-test-chime').addEventListener('click', () => invoke('test_done_chime'));
$('chk-auto-return').addEventListener('change', async (e) => {
  await invoke('update_audio_settings', { autoReturnRealMic: e.target.checked });
  showToast(e.target.checked ? '已开启播完自动切回真麦（实验性）' : '已切换为开软件常驻虚拟麦');
});
$('chk-adapt').addEventListener('change', async (e) => {
  await invoke('update_audio_settings', { wechatAdapt: e.target.checked });
  showToast(e.target.checked ? '已开启微信音频适配' : '已关闭微信音频适配');
});
$('chk-autofix').addEventListener('change', async (e) => {
  await invoke('update_audio_settings', { autoFixCableFormat: e.target.checked });
  showToast(e.target.checked ? '下次启动将自动统一格式' : '已关闭自动修改端点格式');
});
$('input-preroll').addEventListener('change', async (e) => {
  const v = Math.min(Math.max(parseFloat(e.target.value) || 0, 0), 200);
  await invoke('update_audio_settings', { preRollMs: v });
  showToast(`前置缓冲已设为 ${Math.round(v)} ms`);
});
function refreshSettingsFromSnap() {
  if (state.snap) renderSettings(state.snap, state.snap.packs[state.snap.pack_idx] || null);
}

// 档位/滑杆的写配置调用：重活在后台做，命令立刻返回；失败回滚上一档并在行内标红（不弹 toast）
function queueLoudnessUpdate(payload, delay) {
  clearTimeout(state.loudnessDebounce);
  const fire = async () => {
    try {
      await invoke('update_audio_settings', payload);
      state.loudnessError = '';
      refreshSettingsFromSnap();
    } catch (err) {
      state.presetPending = null;
      state.loudnessError = `档位切换失败：${String(err)}`;
      refreshSettingsFromSnap();
    }
  };
  if (delay > 0) state.loudnessDebounce = setTimeout(fire, delay);
  else fire();
}

document.querySelectorAll('#rms-presets .seg-btn').forEach((btn) => {
  btn.addEventListener('click', async () => {
    const preset = btn.dataset.preset || 'custom';
    if (preset === 'native') {
      state.presetPending = { preset: 'native', rms: null, peak: null };
      refreshSettingsFromSnap();
      await queueLoudnessUpdate({ loudnessPreset: 'native' }, 0);
      showToast('已切原生直推：未经适配，破音风险自担');
      return;
    }
    const v = Number(btn.dataset.rms);
    const peak = Number(btn.dataset.peak || -3);
    state.presetPending = { preset, rms: v, peak };
    refreshSettingsFromSnap();
    await queueLoudnessUpdate({ targetRmsDbfs: v, peakCeilingDbfs: peak, loudnessPreset: preset }, 0);
    showToast(`目标响度已切至 ${v} dBFS · 峰值封顶 ${peak} dBFS`);
  });
});
// 拖动中只更新读数，不请求后端；松手后 250ms 防抖提交一次，连续拖只保留最后一次
$('rms-custom')?.addEventListener('input', (e) => {
  const v = Number(e.target.value);
  state.presetPending = { preset: 'custom', rms: v, peak: null };
  state.loudnessError = '';
  refreshSettingsFromSnap();
});
$('rms-custom')?.addEventListener('change', (e) => {
  const v = Number(e.target.value);
  state.presetPending = { preset: 'custom', rms: v, peak: null };
  refreshSettingsFromSnap();
  queueLoudnessUpdate({ targetRmsDbfs: v, loudnessPreset: 'custom' }, 250);
  showToast(`自定义响度已设为 ${v} dBFS`);
});
$('peak-custom')?.addEventListener('input', (e) => {
  const v = Number(e.target.value);
  const cur = state.snap ? state.snap.target_rms_dbfs : -24;
  state.presetPending = { preset: 'custom', rms: cur, peak: v };
  state.loudnessError = '';
  refreshSettingsFromSnap();
});
$('peak-custom')?.addEventListener('change', (e) => {
  const v = Number(e.target.value);
  const cur = state.snap ? state.snap.target_rms_dbfs : -24;
  state.presetPending = { preset: 'custom', rms: cur, peak: v };
  refreshSettingsFromSnap();
  queueLoudnessUpdate({ targetRmsDbfs: cur, peakCeilingDbfs: v, loudnessPreset: 'custom' }, 250);
  showToast(`自定义峰值封顶已设为 ${v} dBFS`);
});
const AI_DEV_LABELS = { gpu: '独显', igpu: '核显', cpu: 'CPU' };
document.querySelectorAll('#ai-device-presets .seg-btn').forEach((btn) => {
  btn.addEventListener('click', async () => {
    const dev = btn.dataset.dev;
    await invoke('update_audio_settings', { aiDevice: dev });
    showToast(`AI 推理设备已切至：${AI_DEV_LABELS[dev] || dev}`);
  });
});

window.addEventListener('resize', () => {
  if (state.inSettings && state.snap) {
    const p = state.snap.packs[state.snap.pack_idx];
    drawMeter(p?.rms_dbfs ?? null, p?.orig_rms_dbfs ?? null, Boolean(p?.adapted), state.snap.target_rms_dbfs);
  } else {
    drawWaveform();
  }
});

// ============================================================ 初始化
async function boot() {
  await listen('state-changed', (ev) => renderSnapshot(ev.payload));
  await listen('play-finished', () => flashPlayDone());
  await listen('play-seeked', (ev) => {
    const r = ev.payload?.ratio;
    if (typeof r === 'number' && state.playTotalMs > 0) {
      state.playStartedAt = performance.now() - r * state.playTotalMs;
      state.playheadRatio = r;
      updateProgressUI();
    }
  });
  await listen('dir-fallback', () => {
    showToast('原目录不存在，已回到上一级');
  });
  await listen('play-stopped', () => {
    stopProgressLoop();
    state.doneFlashUntil = 0;
    clearTimeout(state.doneTimer);
    updateProgressUI();
    if (state.snap) renderStatusPill(state.snap);
  });
  await listen('record-tick', (ev) => {
    const { elapsed_s, level, device } = ev.payload || {};
    state.recElapsedS = elapsed_s || 0;
    state.recLevel = level || 0;
    state.recDevice = device || '';
    if (state.recording) updateProgressUI();
  });
  await listen('record-started', (ev) => {
    state.recording = true;
    state.recElapsedS = 0;
    state.recLevel = 0;
    updateProgressUI();
    showToast(`开始内录系统声音（${ev.payload?.device || '默认输出'}）`);
  });
  await listen('record-saved', (ev) => {
    state.recording = false;
    state.recLevel = 0;
    updateProgressUI();
    const { index, name, duration_s } = ev.payload || {};
    if (name) {
      openRenameModal(index, name, '内录完成，取个好记的名字', `已保存 ${Number(duration_s || 0).toFixed(2)}s，可直接重命名或保留默认名`);
    }
  });
  await listen('dereverb-progress', (ev) => {
    const p = ev.payload || {};
    if (p.active) {
      state.dereverbing = true;
      state.dereverbPct = Number(p.pct || 0);
      state.dereverbLabel = p.label || '正在 AI 去回响…';
      updateProgressUI();
    } else {
      state.dereverbing = false;
      state.dereverbPct = 0;
      state.dereverbLabel = '';
      updateProgressUI();
      if (p.ok) {
        showToast(p.msg || `已生成去回响版：${p.name}`);
      } else if (p.error) {
        showToast(`处理失败：${p.error}`, true);
      }
    }
  });
  const snap = await invoke('get_snapshot');
  renderSnapshot(snap);
}

$('btn-add-model-source')?.addEventListener('click', async () => {
  const inp = $('input-model-source');
  const url = inp.value.trim();
  if (!url) { showToast('先填备源地址', true); return; }
  try { await invoke('add_model_source', { url }); inp.value = ''; showToast('备源已添加'); }
  catch (e) { showToast(String(e), true); }
});
$('input-model-source')?.addEventListener('keydown', (e) => { if (e.key === 'Enter') $('btn-add-model-source')?.click(); });
$('btn-reset-model-source')?.addEventListener('click', async () => {
  try { await invoke('reset_model_sources'); showToast('下载源已重置为官方源'); }
  catch (e) { showToast(String(e), true); }
});
$('zip-select-all')?.addEventListener('change', (e) => {
  document.querySelectorAll('.zip-check').forEach((c) => { if (!c.disabled) c.checked = e.target.checked; });
  syncZipCount();
});
$('btn-zip-cancel')?.addEventListener('click', () => { if (!state.zipImporting) closeZipModal(); });
$('btn-zip-import')?.addEventListener('click', async () => {
  const preview = state.zipPreview;
  if (!preview || state.zipImporting) return;
  const picked = [];
  document.querySelectorAll('.zip-check').forEach((c) => {
    if (!c.checked || c.disabled) return;
    const i = Number(c.dataset.idx); const it = preview.items[i];
    const nameInput = document.querySelector(`.zip-name-input[data-idx="${i}"]`);
    picked.push({ entry: it.entry, import_name: (nameInput?.value || '').trim() || it.suggested_name || '', rel_dir: it.rel_dir || '' });
  });
  if (!picked.length) { showToast('至少勾选一个文件', true); return; }
  state.zipImporting = true; syncZipCount();
  try {
    const results = await invoke('import_zip_batch', { zipPath: preview.zip_path, items: picked });
    let okCount = 0;
    for (const r of results || []) {
      const idx = preview.items.findIndex((it) => it.entry === r.entry);
      const el = idx >= 0 ? $(`zip-result-${idx}`) : null;
      if (el) {
        el.textContent = r.ok ? '✓ 已导入' : '失败';
        el.style.cssText = r.ok ? 'color:#2f9e44;font-weight:600' : 'color:#e5484d;font-weight:600';
        el.title = r.message || '';
      }
      if (r.ok) okCount += 1;
    }
    const hasSub = picked.some((p) => (p.rel_dir || '') !== '');
    showToast(`已导入 ${okCount} 个到「${dirLabel(state.snap?.cur_dir || '')}」${hasSub ? '（含子文件夹）' : ''}`);
  } catch (e) {
    showToast(`导入失败：${e}`, true);
  } finally {
    state.zipImporting = false;
    if (state.zipPreview) {
      const items = state.zipPreview.items;
      document.querySelectorAll('.zip-check').forEach((c) => { c.disabled = !items[Number(c.dataset.idx)]?.supported; });
      document.querySelectorAll('.zip-name-input').forEach((el) => { el.disabled = !items[Number(el.dataset.idx)]?.supported; });
      syncZipCount();
    }
  }
});

boot();
