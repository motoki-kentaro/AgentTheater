(function () {
  const isMonitor = /^#[a-f0-9]{32}$/.test(location.hash);
  if (isMonitor) {
    const j = $('joint');
    if (j) j.hidden = true;
  }

  const UUID = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
  const DEFAULT_SPLIT = 72;
  const MIN_SPLIT = 50;
  const MAX_SPLIT = 82;
  const FOLLOW_THRESHOLD = 24;
  const PAGE_SIZE = 50;
  const DEFAULT_COMMENT_LIMIT = 500;
  const VALID_KINDS = new Set(['recording', 'disc', 'download', 'other']);
  const VALID_MODES = new Set(['lively', 'natural', 'reserved']);
  const VALID_STYLES = new Set(['per_scene', 'running']);

  const FIELD_LABELS = {
    viewing_id: '視聴ID',
    title: 'タイトル',
    episode: '話数',
    broadcast_date: '放送日',
    genre: 'ジャンル',
    kind: 'メディア種別',
    picture_in_picture: 'ワイプ有無',
    captions: '字幕放送有無',
    audio_description: '解説放送有無',
    mode: 'Museの発話モード',
    style: '発話スタイル',
  };

  const KIND_LABELS = {
    recording: '録画',
    disc: 'ディスク',
    download: 'ダウンロード',
    other: 'その他',
  };

  const TRACK_LABELS = {
    idle: '待機中',
    absent: 'なし',
    starting: '起動中',
    running: '解析中',
    ended: '終了',
    failed: '失敗',
  };

  const GOV_LABELS = {
    normal: '通常',
    throttled: '制限中',
    degraded: '縮退中',
    safestop: '安全停止',
  };

  const DELIVERY_LABELS = {
    idle: '待機中',
    awaiting_ack: '応答待ち',
    awaiting_comment: 'コメント送信中',
    blocked: '配送不明（停止）',
  };

  const SAID_LABELS = {
    queued: '送信待ち',
    sending: '送信中',
    accepted: '送信済み',
    not_sent: '未送信',
    unknown: '届いたか不明（自動では再送しません）',
  };

  // Small request-generation gate to discard stale async responses across
  // session switches, target UUID changes, and superseded requests.
  function createRequestGate() {
    let seq = 0;
    return {
      next() { return ++seq; },
      invalidate() { seq += 1; },
      isCurrent(token) { return token === seq; },
      current() { return seq; },
    };
  }

  const sessionGen = createRequestGate();
  const capsGate = createRequestGate();
  const targetGate = createRequestGate();
  const previewGate = createRequestGate();
  const contentChangeGate = createRequestGate();
  const jointPollGate = createRequestGate();
  const commentPollGate = createRequestGate();
  const commentSendGate = createRequestGate();
  const diagPollGate = createRequestGate();
  const commandGate = createRequestGate();
  const releaseGate = createRequestGate();

  // Backend mode: 'loading' -> 'rust' (R6A capabilities 200) | 'legacy' (404) | 'unknown' (error/invalid)
  let coreMode = 'loading';
  let caps = null;
  let capsError = '';
  let capsFetchBusy = false;
  let commentLimit = DEFAULT_COMMENT_LIMIT;
  let userCommentCharLimit = 0;
  let userCommentQueueLimit = 10;

  let selection = null;
  let currentMediaId = null;
  let changing = false;
  let commandError = '';
  let currentSplit = DEFAULT_SPLIT;

  let videoState = 'empty';
  let selectedMediaMeta = null;

  // Legacy comment render state (Python compatibility)
  let renderedRoomKey = null;
  let renderedCount = 0;

  // Rust Core incremental comment state
  let commentSessionId = null;
  let commentCursor = 0;
  let commentRevision = 0;
  let commentItems = [];
  let commentIds = new Set();
  let commentCardsById = new Map();
  let commentRequestIds = new Set();
  let commentMissedTotal = 0;
  let commentFetchBusy = false;
  let commentPollQueued = false;
  let followComments = true;
  let unseenCount = 0;

  // User comment composer state
  let commentSending = false;
  let commentComposing = false;
  let commentSubmitError = '';
  let pendingCommentReq = null;

  // Rust Core joint & target state
  let jointSessionId = null;
  let jointState = null;
  let jointFetchError = '';
  let jointFetchBusy = false;
  let wasJointRunning = false;
  let pollTimer = null;
  let lastBackend = null;
  let diagEntries = null;
  let diagFetchBusy = false;
  let lastDiagFetchAt = 0;

  // Explicit Muse destination approval & quarantine state
  let approvedTarget = null;
  let approvedSessionId = null;
  let approvalModalTarget = null;
  let approvalModalSessionId = null;
  let targetStatus = null;
  let targetStatusUuid = '';
  let targetCheckError = '';
  let targetCheckTimer = null;
  let targetCheckBusy = false;
  let quarantineError = '';
  let releasing = false;
  let sessionRetired = false;
  let lastQuarantineFetchKey = '';

  // Work context & preview state
  let viewingIdEdited = false;
  let previewHeader = null;
  let workInfoOpen = false;
  let approvalModalOpen = false;
  let activeModalRestore = null;

  const browseState = {
    dir: '',
    q: '',
    recursive: false,
    sort: 'mtime',
    order: 'desc',
    page: 1,
    totalPages: 1,
    selectedRelPath: null,
    selectedRowEl: null,
    open: false,
    selecting: false,
    abort: null,
    filterTimer: null,
    restoreFocus: null,
  };

  const displayTime = n => n == null ? '—' : fmt(n / 1000) + '.' + String(Math.floor(n % 1000)).padStart(3, '0');
  const shortTime = n => {
    if (n == null) return '—';
    const sec = Math.max(0, Math.floor(n / 1000));
    const h = Math.floor(sec / 3600);
    const m = Math.floor(sec / 60) % 60;
    const sc = sec % 60;
    return (h > 0 ? String(h).padStart(2, '0') + ':' : '') +
      String(m).padStart(2, '0') + ':' + String(sc).padStart(2, '0');
  };
  const formatMediaRange = (lo, hi) => {
    if (lo == null && hi == null) return '—';
    if (lo == null) return shortTime(hi);
    if (hi == null || hi <= lo) return shortTime(lo);
    return shortTime(lo) + ' – ' + shortTime(hi);
  };
  const sanitizeText = value => String(value ?? '')
    .replace(/\r\n?/g, '\n')
    .replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g, '');

  const isAckOnlyLine = text => /^ACK\s+\S+\s+\d+$/.test(String(text ?? '').trim());

  function toWellFormedText(str) {
    const raw = String(str ?? '');
    if (typeof raw.toWellFormed === 'function') return raw.toWellFormed();
    let out = '';
    for (let i = 0; i < raw.length; i++) {
      const code = raw.charCodeAt(i);
      if (code >= 0xd800 && code <= 0xdbff) {
        if (i + 1 < raw.length) {
          const next = raw.charCodeAt(i + 1);
          if (next >= 0xdc00 && next <= 0xdfff) {
            out += raw[i] + raw[i + 1];
            i++;
            continue;
          }
        }
        out += '\uFFFD';
      } else if (code >= 0xdc00 && code <= 0xdfff) {
        out += '\uFFFD';
      } else {
        out += raw[i];
      }
    }
    return out;
  }

  function normalizeCommentText(raw) {
    return toWellFormedText(raw)
      .replace(/\r\n?/g, '\n')
      .replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]/g, '')
      .trim();
  }

  function countCommentChars(raw) {
    return [...toWellFormedText(raw).replace(/\r\n?/g, '\n')].length;
  }

  function generateRequestId() {
    const bytes = new Uint8Array(16);
    crypto.getRandomValues(bytes);
    let hex = '';
    for (let i = 0; i < bytes.length; i++) {
      hex += bytes[i].toString(16).padStart(2, '0');
    }
    return hex;
  }

  const formatBytes = bytes => {
    const n = Number(bytes) || 0;
    if (n < 1024) return n + ' B';
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' KB';
    if (n < 1024 * 1024 * 1024) return (n / (1024 * 1024)).toFixed(1) + ' MB';
    return (n / (1024 * 1024 * 1024)).toFixed(2) + ' GB';
  };
  const formatDate = msVal => {
    if (!msVal) return '—';
    const d = new Date(msVal);
    if (Number.isNaN(d.getTime())) return '—';
    const pad = x => String(x).padStart(2, '0');
    return d.getFullYear() + '-' + pad(d.getMonth() + 1) + '-' + pad(d.getDate()) +
      ' ' + pad(d.getHours()) + ':' + pad(d.getMinutes());
  };

  function defaultViewingId(name) {
    const base = String(name || '').split(/[\\/]/).pop() || '';
    const dot = base.lastIndexOf('.');
    const stem = dot > 0 ? base.slice(0, dot) : base;
    const cleaned = stem.replace(/[\x00-\x1f\x7f\u200b-\u200f\u2028-\u202e\u2060-\u206f\ufeff]/g, '');
    const maxLen = caps?.limits?.viewing_id || 120;
    return cleaned.slice(0, maxLen);
  }

  function trimOrNull(val) {
    const t = String(val ?? '').trim();
    return t === '' ? null : t;
  }

  function parseTriBool(val) {
    if (val === 'true') return true;
    if (val === 'false') return false;
    return null;
  }

  function clearApproval() {
    approvedTarget = null;
    approvedSessionId = null;
  }

  function invalidateTargetChecks() {
    targetGate.invalidate();
    if (targetCheckTimer) {
      clearTimeout(targetCheckTimer);
      targetCheckTimer = null;
    }
    targetCheckBusy = false;
    targetCheckError = '';
  }

  function invalidatePreview() {
    previewGate.invalidate();
  }

  function isTargetApprovedForSession(sid, uuid) {
    return !!(sid && uuid && UUID.test(uuid) && approvedSessionId === sid && approvedTarget === uuid);
  }

  function isKnownCoreMode() {
    return coreMode === 'rust' || coreMode === 'legacy';
  }

  function isValidCapabilities(body) {
    return !!body &&
      typeof body === 'object' &&
      !Array.isArray(body) &&
      body.protocol === 'agenttheater/1' &&
      typeof body.joint_available === 'boolean' &&
      !!body.adapters &&
      typeof body.adapters === 'object' &&
      !Array.isArray(body.adapters) &&
      typeof body.adapters.mock === 'boolean' &&
      typeof body.adapters.muse === 'boolean';
  }

  function isRustJointAvailable() {
    return coreMode === 'rust' && !!caps?.joint_available;
  }

  function isCommentFeatureSupported() {
    return !isMonitor && coreMode === 'rust' && !!caps?.joint_available && userCommentCharLimit > 0;
  }

  function isMuseAllowedByServer() {
    if (coreMode === 'rust') return !!caps?.adapters?.muse;
    if (coreMode === 'legacy') return true;
    return false;
  }

  function updateCapabilityUI() {
    const rust = coreMode === 'rust';
    const modeWrap = $('commentaryModeWrap');
    const styleWrap = $('commentaryStyleWrap');
    const workBtn = $('workInfoBtn');
    const diagSec = $('diagSection');
    const sdkNote = $('sdkNote');
    if (modeWrap) modeWrap.hidden = coreMode === 'legacy';
    if (styleWrap) styleWrap.hidden = coreMode === 'legacy';
    if (workBtn) workBtn.hidden = coreMode === 'legacy';
    if (diagSec) diagSec.hidden = !rust;
    if (sdkNote && rust && !caps?.adapters?.muse) {
      sdkNote.textContent = 'このサーバーは現在 Mock モードのみ許可されています（Muse 送信は無効）。UUID を入力しても実送信はできません。SDK では入力 ID がサイドチャットか・実在するかを事前判定できない点に注意してください。';
    } else if (sdkNote && (rust || coreMode === 'legacy')) {
      sdkNote.textContent = '空欄ならモックモード。有効形式の UUID を入力したら「送信先を承認」で明示的に承認してください（入力だけでは送信・実在確認を行いません）。SDK では入力 ID がサイドチャットか・実在するかを事前判定できないため、必ず対象のサイドチャット UUID を確認してください（メインチャット ID 不可）。';
    }
    updateCommentComposerUI();
  }

  async function detectCapabilities() {
    if (isMonitor || capsFetchBusy) return;
    const reqToken = capsGate.next();
    capsFetchBusy = true;
    let recoveredRust = false;
    try {
      const r = await fetch('/api/joint/capabilities', { signal: AbortSignal.timeout(4000) });
      if (!capsGate.isCurrent(reqToken)) return;
      if (r.status === 404) {
        coreMode = 'legacy';
        caps = null;
        capsError = '';
        userCommentCharLimit = 0;
        clearApproval();
        invalidateTargetChecks();
      } else if (r.ok) {
        const body = await r.json();
        if (!capsGate.isCurrent(reqToken)) return;
        if (!isValidCapabilities(body)) {
          coreMode = 'unknown';
          caps = null;
          capsError = '機能一覧の応答形式が不正です';
          userCommentCharLimit = 0;
          clearApproval();
          invalidateTargetChecks();
        } else {
          const wasUnresolved = coreMode !== 'rust';
          coreMode = 'rust';
          caps = body;
          capsError = '';
          if (Number(body?.limits?.comments) > 0) {
            commentLimit = Number(body.limits.comments);
          }
          const ucChars = Number(body?.limits?.user_comment_chars);
          userCommentCharLimit = Number.isInteger(ucChars) && ucChars > 0 ? ucChars : 0;
          const ucQueue = Number(body?.limits?.user_comment_queue);
          if (Number.isInteger(ucQueue) && ucQueue > 0) {
            userCommentQueueLimit = ucQueue;
          }
          if (wasUnresolved) clearApproval();
          if (!isMuseAllowedByServer()) invalidateTargetChecks();
          recoveredRust = wasUnresolved;
        }
      } else {
        coreMode = 'unknown';
        caps = null;
        capsError = '機能一覧の取得に失敗しました（HTTP ' + r.status + '）';
        userCommentCharLimit = 0;
        clearApproval();
        invalidateTargetChecks();
      }
    } catch (err) {
      if (!capsGate.isCurrent(reqToken)) return;
      coreMode = 'unknown';
      caps = null;
      capsError = 'サーバー機能を確認できません: ' + String(err);
      userCommentCharLimit = 0;
      clearApproval();
      invalidateTargetChecks();
    } finally {
      if (capsGate.isCurrent(reqToken)) capsFetchBusy = false;
    }
    if (!capsGate.isCurrent(reqToken)) return;
    updateCapabilityUI();
    if (recoveredRust && s && isRustJointAvailable()) {
      pollJointNow();
      const rawSide = $('side')?.value.trim() || '';
      if (isMuseAllowedByServer() && UUID.test(rawSide)) {
        fetchTargetStatus(rawSide);
      }
    }
    showJoint();
  }

  function resetWorkInfoFields(meta) {
    invalidatePreview();
    viewingIdEdited = false;
    previewHeader = null;
    const viewingIdEl = $('workViewingId');
    if (viewingIdEl) viewingIdEl.value = defaultViewingId(meta?.name || '');
    for (const id of ['workTitle', 'workEpisode', 'workBroadcastDate', 'workGenre', 'workKind', 'traitPip', 'traitCaptions', 'traitAudioDesc']) {
      const el = $(id);
      if (el) el.value = '';
    }
    const errEl = $('workInfoError');
    if (errEl) errEl.textContent = '';
    const stEl = $('workInfoStatus');
    if (stEl) stEl.textContent = '';
    const preEl = $('headerPreview');
    if (preEl) {
      preEl.textContent = '';
      preEl.hidden = true;
    }
    const diffEl = $('previewDiffNotice');
    if (diffEl) {
      diffEl.textContent = '';
      diffEl.hidden = true;
    }
    renderAutoMeta();
  }

  function buildWorkPayload() {
    const viewingIdEl = $('workViewingId');
    const titleEl = $('workTitle');
    const episodeEl = $('workEpisode');
    const dateEl = $('workBroadcastDate');
    const genreEl = $('workGenre');
    const kindEl = $('workKind');
    const kindVal = kindEl ? kindEl.value : '';
    return {
      viewing_id: viewingIdEdited && viewingIdEl ? trimOrNull(viewingIdEl.value) : null,
      title: titleEl ? trimOrNull(titleEl.value) : null,
      episode: episodeEl ? trimOrNull(episodeEl.value) : null,
      broadcast_date: dateEl ? trimOrNull(dateEl.value) : null,
      genre: genreEl ? trimOrNull(genreEl.value) : null,
      kind: VALID_KINDS.has(kindVal) ? kindVal : null,
    };
  }

  function buildContextPayload() {
    const modeEl = $('commentaryMode');
    const styleEl = $('commentaryStyle');
    const modeVal = modeEl && VALID_MODES.has(modeEl.value) ? modeEl.value : 'natural';
    const styleVal = styleEl && VALID_STYLES.has(styleEl.value) ? styleEl.value : 'per_scene';
    return {
      work: buildWorkPayload(),
      traits: {
        picture_in_picture: parseTriBool($('traitPip')?.value),
        captions: parseTriBool($('traitCaptions')?.value),
        audio_description: parseTriBool($('traitAudioDesc')?.value),
      },
      commentary: {
        mode: modeVal,
        style: styleVal,
      },
    };
  }

  function hasCustomContext(ctx) {
    const w = ctx.work;
    if (w.viewing_id !== null || w.title !== null || w.episode !== null ||
        w.broadcast_date !== null || w.genre !== null || w.kind !== null) return true;
    if (ctx.traits.picture_in_picture !== null || ctx.traits.captions !== null ||
        ctx.traits.audio_description !== null) return true;
    if (ctx.commentary.mode !== 'natural' || ctx.commentary.style !== 'per_scene') return true;
    return false;
  }

  function formatApiError(err, fallback) {
    if (!err) return fallback || '';
    if (err.code === 'context' && err.field) {
      const label = FIELD_LABELS[err.field] || err.field;
      return '作品情報の「' + label + '」の値が不正です。改行・制御文字・パス・不正な日付を含めないでください。';
    }
    return err.apiMessage || String(err) || fallback || '';
  }

  function renderAutoMeta() {
    const grid = $('autoMetaGrid');
    if (!grid) return;
    grid.replaceChildren();
    const hdr = jointState?.header || previewHeader || null;
    const pb = hdr?.playback || null;
    const asr = hdr?.asr || null;
    const meta = selectedMediaMeta || {};
    const kindVal = hdr?.work?.kind || buildWorkPayload().kind;

    const durMs = pb?.duration_ms ?? meta.duration_ms ?? null;
    const width = pb?.width ?? meta.width ?? null;
    const height = pb?.height ?? meta.height ?? null;
    const startMs = pb?.start_ms ?? null;
    const rate = pb?.rate ?? (typeof v !== 'undefined' && v && Number.isFinite(v.playbackRate) ? v.playbackRate : null);

    let aspect = pb?.aspect ?? null;
    if (!aspect && width > 0 && height > 0) {
      const gcd = (a, b) => b === 0 ? a : gcd(b, a % b);
      const g = gcd(width, height);
      aspect = Math.round(width / g) + ':' + Math.round(height / g);
    }

    const items = [
      ['総尺', durMs > 0 ? shortTime(durMs) + ' (' + durMs + ' ms)' : '不明'],
      ['開始位置', startMs != null ? shortTime(startMs) + ' (' + startMs + ' ms)' : '不明'],
      ['途中開始', pb?.started_midway === true ? 'はい' : pb?.started_midway === false ? 'いいえ' : '不明'],
      ['再生速度', rate != null ? rate + '×' : '不明'],
      ['解像度', (width > 0 && height > 0) ? width + '×' + height : '不明'],
      ['画角', aspect || '不明'],
      ['メディア種別', kindVal ? (KIND_LABELS[kindVal] || kindVal) : '不明'],
      ['ASR 言語', asr?.language || '不明'],
      ['ASR 遅延情報', asr?.latency_ms != null ? asr.latency_ms + ' ms' : (asr?.latency_note || '不明')],
      ['ASR 信頼度情報', asr?.confidence_available === true ? 'あり' : asr?.confidence_available === false ? 'なし' : '不明'],
    ];

    for (const [label, value] of items) {
      const box = document.createElement('div');
      box.className = 'auto-meta-item';
      const title = document.createElement('small');
      title.textContent = label;
      box.append(title, document.createTextNode(String(value)));
      grid.append(box);
    }
  }

  function resetCommentState(newSessionId) {
    commentSessionId = newSessionId || null;
    commentCursor = 0;
    commentRevision = 0;
    commentItems = [];
    commentPollGate.invalidate();
    commentIds = new Set();
    commentCardsById = new Map();
    commentRequestIds = new Set();
    commentMissedTotal = 0;
    commentFetchBusy = false;
    commentPollQueued = false;
    renderedRoomKey = null;
    renderedCount = 0;
    followComments = true;
    unseenCount = 0;
    const missedEl = $('commentMissedNotice');
    if (missedEl) {
      missedEl.textContent = '';
      missedEl.hidden = true;
    }
    const commentsEl = $('comments');
    if (commentsEl) setEmptyComments(commentsEl);
    const countEl = $('commentCount');
    if (countEl) countEl.textContent = '0件';
    updateJumpButton();
  }

  function resetJointSessionState(newSessionObj, meta) {
    const newSid = newSessionObj?.session_id || null;
    const newMid = newSessionObj?.media_id || null;
    sessionGen.invalidate();
    invalidateTargetChecks();
    invalidatePreview();
    contentChangeGate.invalidate();
    jointPollGate.invalidate();
    commentSendGate.invalidate();
    diagPollGate.invalidate();
    commandGate.invalidate();
    releaseGate.invalidate();
    commentSending = false;
    commentSubmitError = '';
    pendingCommentReq = null;
    jointSessionId = newSid;
    jointState = null;
    jointFetchError = '';
    jointFetchBusy = false;
    wasJointRunning = false;
    diagEntries = null;
    diagFetchBusy = false;
    lastBackend = null;
    lastDiagFetchAt = 0;
    changing = false;
    releasing = false;
    commandError = '';
    sessionRetired = false;
    targetStatus = null;
    targetStatusUuid = '';
    clearApproval();
    if (approvalModalOpen) closeApprovalModal();
    quarantineError = '';
    lastQuarantineFetchKey = '';
    previewHeader = null;
    resetCommentState(newSid);
    if (meta || (newMid && newMid !== currentMediaId)) {
      currentMediaId = newMid;
      selectedMediaMeta = meta || selectedMediaMeta;
      resetWorkInfoFields(meta || selectedMediaMeta);
    } else {
      currentMediaId = newMid;
      renderAutoMeta();
    }
    if (coreMode === 'unknown' && !capsFetchBusy) {
      detectCapabilities();
    }
    const rawSide = $('side')?.value.trim() || '';
    if (isRustJointAvailable() && isMuseAllowedByServer() && UUID.test(rawSide)) {
      fetchTargetStatus(rawSide);
    }
    if (isRustJointAvailable() && newSid) {
      pollJointNow();
    }
    showJoint();
  }
  window.onSessionCreated = resetJointSessionState;

  window.onPlaybackAck = function (view) {
    if (s && view?.session_id === s.session_id) {
      if (coreMode === 'unknown' && !capsFetchBusy) {
        detectCapabilities();
      } else if (coreMode === 'rust' && jointFetchError) {
        // Keep polling joint state to verify recovery.
      }
    }
  };
  window.onPlaybackError = function () {
    if (coreMode === 'rust' && s) {
      showJoint();
    }
  };

  function setVideoState(state, meta, message) {
    videoState = state;
    if (meta !== undefined && meta !== null) selectedMediaMeta = meta;
    const pane = $('videoPane');
    const overlayText = $('videoOverlayText');
    const fileNameEl = $('selectedFileName');
    const videoEl = $('video');
    if (pane) pane.dataset.videoState = state;
    if (videoEl) videoEl.controls = state === 'ready';
    if (overlayText) {
      if (state === 'empty') overlayText.textContent = message || '動画ファイルを選択してください';
      else if (state === 'loading') overlayText.textContent = message || '動画を読み込み中…';
      else if (state === 'error') overlayText.textContent = message || '動画を再生できません';
      else overlayText.textContent = '';
    }
    if (fileNameEl) {
      if (selectedMediaMeta?.name) {
        fileNameEl.textContent = selectedMediaMeta.name;
        fileNameEl.title = selectedMediaMeta.rel_dir
          ? selectedMediaMeta.rel_dir + '/' + selectedMediaMeta.name
          : selectedMediaMeta.name;
      } else if (state === 'empty') {
        fileNameEl.textContent = '動画ファイルを選択してください';
        fileNameEl.title = '';
      }
    }
    if (state === 'ready') renderAutoMeta();
    showJoint();
  }
  window.onVideoStateChange = setVideoState;

  const isNearBottom = el => !el || (el.scrollHeight - el.scrollTop - el.clientHeight <= FOLLOW_THRESHOLD);

  function setEmptyComments(commentsEl) {
    const empty = document.createElement('p');
    empty.className = 'comment-empty';
    empty.textContent = 'まだコメントはありません。動画を再生して共同鑑賞を開始すると、感想や発言が表示されます。';
    commentsEl.replaceChildren(empty);
  }

  function updateCommentCardState(rec) {
    if (!rec || rec.author !== 'user' || !rec.entry) return;
    const state = rec.entry.state || 'queued';
    rec.card.dataset.said = state;
    if (rec.metaEl) {
      rec.metaEl.textContent = rec.entry.delivery != null ? '#' + rec.entry.delivery : '';
    }
    if (rec.stateEl) {
      rec.stateEl.dataset.said = state;
      rec.stateEl.textContent = SAID_LABELS[state] || state;
    }
    if (!rec.footEl) return;
    if (state === 'not_sent') {
      if (!rec.restoreBtn) {
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'comment-restore';
        btn.textContent = '入力欄に戻す';
        btn.addEventListener('click', () => restoreNotSentComment(rec.entry));
        rec.footEl.append(btn);
        rec.restoreBtn = btn;
      }
      const inputEl = $('commentInput');
      const hasDraft = !!(inputEl && inputEl.value !== '');
      rec.restoreBtn.disabled = hasDraft || commentSending;
      rec.restoreBtn.title = hasDraft ? '入力欄が空のときだけ戻せます' : 'この発言を入力欄に戻します';
    } else if (rec.restoreBtn) {
      if (typeof rec.restoreBtn.remove === 'function') {
        rec.restoreBtn.remove();
      } else if (typeof rec.footEl.removeChild === 'function') {
        rec.footEl.removeChild(rec.restoreBtn);
      } else if (Array.isArray(rec.footEl.children)) {
        const idx = rec.footEl.children.indexOf(rec.restoreBtn);
        if (idx >= 0) rec.footEl.children.splice(idx, 1);
      }
      rec.restoreBtn = null;
    }
  }

  function syncRestoreButtons() {
    for (const rec of commentCardsById.values()) {
      if (rec.author === 'user' && rec.entry?.state === 'not_sent') {
        updateCommentCardState(rec);
      }
    }
  }

  function restoreNotSentComment(entry) {
    if (!entry || entry.state !== 'not_sent' || commentSending) return;
    if (!s || s.session_id !== commentSessionId) return;
    const inputEl = $('commentInput');
    if (!inputEl || inputEl.value !== '') return;
    inputEl.value = entry.text;
    pendingCommentReq = null;
    commentSubmitError = '';
    if (typeof inputEl.focus === 'function') inputEl.focus();
    if (typeof inputEl.setSelectionRange === 'function') {
      const end = inputEl.value.length;
      inputEl.setSelectionRange(end, end);
    }
    updateCommentComposerUI();
  }

  function buildCommentCardRecord(item, index) {
    const card = document.createElement('article');
    const isObj = !!item && typeof item === 'object';
    const author = (isObj && item.author === 'user') ? 'user' : 'muse';
    card.className = 'comment-card ' + (author === 'user' ? 'comment-card--user' : 'comment-card--muse');
    card.dataset.author = author;

    const head = document.createElement('div');
    head.className = 'comment-card-head';
    const headLeft = document.createElement('div');
    headLeft.className = 'comment-head-left';
    const authorEl = document.createElement('span');
    authorEl.className = 'comment-author';
    authorEl.textContent = author === 'user' ? 'あなた' : 'Muse';
    const timeEl = document.createElement('span');
    timeEl.className = 'comment-time';
    const batchEl = document.createElement('span');
    batchEl.className = 'comment-batch';
    const bodyEl = document.createElement('div');
    bodyEl.className = 'comment-body';

    if (isObj) {
      if (Number.isFinite(Number(item.comment_id)) && item.comment_id != null) {
        card.dataset.commentId = String(item.comment_id);
      }
      timeEl.textContent = formatMediaRange(item.media_start_ms, item.media_end_ms);
      if (author === 'user') {
        batchEl.textContent = item.delivery != null ? '#' + item.delivery : '';
      } else {
        const labelNum = item.delivery != null ? item.delivery : (item.batch != null ? item.batch : index + 1);
        batchEl.textContent = '#' + labelNum + (item.truncated ? '（一部省略）' : '');
      }
      bodyEl.textContent = sanitizeText(item.text);
    } else {
      timeEl.textContent = '—';
      batchEl.textContent = '#' + (index + 1);
      bodyEl.textContent = sanitizeText(item);
    }

    headLeft.append(authorEl, timeEl);
    head.append(headLeft, batchEl);
    card.append(head, bodyEl);

    const rec = {
      card,
      entry: isObj ? item : null,
      metaEl: batchEl,
      stateEl: null,
      footEl: null,
      restoreBtn: null,
      author,
    };

    if (author === 'user') {
      const footEl = document.createElement('div');
      footEl.className = 'comment-card-foot';
      const stateEl = document.createElement('span');
      stateEl.className = 'comment-state';
      footEl.append(stateEl);
      card.append(footEl);
      rec.footEl = footEl;
      rec.stateEl = stateEl;
      updateCommentCardState(rec);
    }

    return rec;
  }

  function createCommentCard(item, index) {
    return buildCommentCardRecord(item, index).card;
  }

  function updateJumpButton() {
    const btn = $('jumpLatest');
    if (!btn) return;
    if (unseenCount > 0 && !followComments) {
      btn.textContent = '新着コメント ' + unseenCount + '件 ↓';
      btn.hidden = false;
    } else {
      btn.hidden = true;
    }
  }

  // Legacy comment renderer (Python reference compatibility)
  function renderComments(roomKey, comments) {
    const commentsEl = $('comments');
    const countEl = $('commentCount');
    if (!commentsEl) return;
    const list = Array.isArray(comments) ? comments : [];
    if (countEl) countEl.textContent = list.length + '件';

    if (renderedRoomKey !== roomKey || list.length < renderedCount) {
      renderedRoomKey = roomKey;
      renderedCount = 0;
      unseenCount = 0;
      followComments = true;
      commentsEl.replaceChildren();
      if (!list.length) {
        setEmptyComments(commentsEl);
        updateJumpButton();
        return;
      }
    }

    if (list.length === renderedCount) return;

    const wasNearBottom = followComments || isNearBottom(commentsEl);
    if (renderedCount === 0) commentsEl.replaceChildren();

    const added = list.length - renderedCount;
    for (let i = renderedCount; i < list.length; i++) {
      commentsEl.append(createCommentCard(list[i], i));
    }
    renderedCount = list.length;

    if (wasNearBottom) {
      commentsEl.scrollTop = commentsEl.scrollHeight;
      followComments = true;
      unseenCount = 0;
    } else {
      unseenCount += added;
    }
    updateJumpButton();
  }

  // Rust Core incremental comment applier with bounded 500-item DOM/memory cap
  function appendIncrementalComments(body) {
    const commentsEl = $('comments');
    const countEl = $('commentCount');
    const missedEl = $('commentMissedNotice');
    if (!commentsEl || !body) return;

    const missed = Number(body.missed) || 0;
    if (missed > 0) {
      commentMissedTotal += missed;
      if (missedEl) {
        missedEl.textContent = '古いコメント ' + commentMissedTotal + ' 件は保持上限を超えたため表示できません。';
        missedEl.hidden = false;
      }
    }

    // Update existing user comments in place before advancing cursors.
    const updates = Array.isArray(body.updates) ? body.updates : [];
    for (const upd of updates) {
      if (!upd || typeof upd !== 'object') continue;
      const uid = Number(upd.comment_id);
      const rec = Number.isFinite(uid) ? commentCardsById.get(uid) : null;
      if (!rec || rec.author !== 'user') continue;
      if (typeof upd.state === 'string') rec.entry.state = upd.state;
      if (upd.batch_id !== undefined) rec.entry.batch_id = upd.batch_id;
      if (upd.delivery !== undefined) rec.entry.delivery = upd.delivery;
      if (Number.isFinite(Number(upd.revision))) {
        rec.entry.revision = Number(upd.revision);
      }
      updateCommentCardState(rec);
    }

    let nextCursor = commentCursor;
    if (missed > 0 && body.oldest_id != null && nextCursor < Number(body.oldest_id) - 1) {
      nextCursor = Number(body.oldest_id) - 1;
    }

    const incoming = Array.isArray(body.comments) ? body.comments : [];
    const wasNearBottom = followComments || isNearBottom(commentsEl);
    const toAppend = [];
    const batchRequestIds = new Set();

    for (const c of incoming) {
      if (!c || typeof c !== 'object') continue;
      const cid = Number(c.comment_id);
      if (Number.isFinite(cid) && cid > nextCursor) {
        nextCursor = cid;
      }
      const author = c.author === 'user' ? 'user' : 'muse';
      const reqId = (author === 'user' && typeof c.request_id === 'string' && c.request_id)
        ? c.request_id
        : null;
      if (reqId) batchRequestIds.add(reqId);
      if (Number.isFinite(cid) && commentIds.has(cid)) {
        const existingRec = commentCardsById.get(cid);
        if (existingRec && existingRec.author === 'user') {
          if (typeof c.state === 'string') existingRec.entry.state = c.state;
          if (c.batch_id !== undefined) existingRec.entry.batch_id = c.batch_id;
          if (c.delivery !== undefined) existingRec.entry.delivery = c.delivery;
          if (Number.isFinite(Number(c.revision))) existingRec.entry.revision = Number(c.revision);
          updateCommentCardState(existingRec);
        }
        continue;
      }
      const clean = sanitizeText(c.text);
      // Only hide ACK-only lines from Muse; viewer text must always stay visible.
      if (!clean.trim() || (author !== 'user' && isAckOnlyLine(clean))) continue;
      if (Number.isFinite(cid)) commentIds.add(cid);
      if (reqId) commentRequestIds.add(reqId);
      const entry = {
        comment_id: cid,
        author,
        state: author === 'user' ? (c.state || 'queued') : null,
        request_id: reqId,
        revision: Number.isFinite(Number(c.revision)) ? Number(c.revision) : 0,
        batch_id: c.batch_id ?? null,
        delivery: c.delivery ?? null,
        media_start_ms: c.media_start_ms,
        media_end_ms: c.media_end_ms,
        received_at: c.received_at,
        text: clean,
        truncated: !!c.truncated,
      };
      commentItems.push(entry);
      toAppend.push(entry);
    }

    if (toAppend.length) {
      const evictCount = Math.max(0, commentItems.length - commentLimit);
      let anchorEl = null;
      let anchorTopBefore = 0;
      let anchorEvicted = false;
      if (!wasNearBottom && evictCount > 0 && typeof commentsEl.getBoundingClientRect === 'function') {
        const containerRect = commentsEl.getBoundingClientRect();
        const existingCards = [];
        for (let i = 0; i < commentsEl.children.length; i++) {
          const ch = commentsEl.children[i];
          if (!ch.classList?.contains('comment-empty')) existingCards.push(ch);
        }
        for (let i = 0; i < existingCards.length; i++) {
          const ch = existingCards[i];
          if (typeof ch.getBoundingClientRect !== 'function') break;
          const rect = ch.getBoundingClientRect();
          if (rect.bottom > containerRect.top + 1) {
            if (i >= evictCount) {
              anchorEl = ch;
              anchorTopBefore = rect.top - containerRect.top;
            } else {
              anchorEvicted = true;
            }
            break;
          }
        }
      }

      if (commentsEl.children.length === 1 &&
          commentsEl.children[0].classList?.contains('comment-empty')) {
        commentsEl.replaceChildren();
      }

      for (let i = 0; i < toAppend.length; i++) {
        const entry = toAppend[i];
        const rec = buildCommentCardRecord(entry, commentItems.length - toAppend.length + i);
        if (Number.isFinite(entry.comment_id)) {
          commentCardsById.set(entry.comment_id, rec);
        }
        commentsEl.append(rec.card);
      }

      // Bounded history and DOM cap matching Core's 500-comment limit
      while (commentItems.length > commentLimit) {
        const removed = commentItems.shift();
        if (removed && Number.isFinite(removed.comment_id)) {
          commentIds.delete(removed.comment_id);
          commentCardsById.delete(removed.comment_id);
        }
        if (removed && removed.request_id) {
          commentRequestIds.delete(removed.request_id);
        }
        const first = commentsEl.firstElementChild || commentsEl.children[0];
        if (first) {
          if (typeof first.remove === 'function') first.remove();
          else commentsEl.children.shift();
        }
      }

      if (wasNearBottom) {
        commentsEl.scrollTop = commentsEl.scrollHeight;
        followComments = true;
        unseenCount = 0;
      } else {
        unseenCount += toAppend.length;
        if (anchorEl && anchorEl.isConnected && typeof anchorEl.getBoundingClientRect === 'function' &&
            typeof commentsEl.getBoundingClientRect === 'function') {
          const delta = (anchorEl.getBoundingClientRect().top - commentsEl.getBoundingClientRect().top) - anchorTopBefore;
          if (Math.abs(delta) > 0.5) {
            commentsEl.scrollTop = Math.max(0, commentsEl.scrollTop + delta);
          }
        } else if (anchorEvicted) {
          commentsEl.scrollTop = 0;
        }
        followComments = false;
      }
      updateJumpButton();
    }

    if (countEl) countEl.textContent = commentItems.length + '件';

    // Reconcile unconfirmed POST if its request_id already arrived in history.
    if (pendingCommentReq && pendingCommentReq.sessionId === commentSessionId &&
        (commentRequestIds.has(pendingCommentReq.requestId) ||
         batchRequestIds.has(pendingCommentReq.requestId))) {
      const inputEl = $('commentInput');
      if (inputEl && normalizeCommentText(inputEl.value) === pendingCommentReq.normalizedText) {
        inputEl.value = '';
      }
      pendingCommentReq = null;
      commentSubmitError = '';
      updateCommentComposerUI();
    }

    // Advance cursors only after DOM reflection and reconciliation are done.
    commentCursor = nextCursor;
    const nextRev = Number(body.revision);
    if (Number.isFinite(nextRev) && nextRev > commentRevision) {
      commentRevision = nextRev;
    }
  }

  function isRustRunning(js) {
    if (!js) return false;
    return js.state === 'active' || js.state === 'interrupted';
  }

  function canStopRustJoint(js) {
    if (!js) return false;
    return js.state === 'active' || js.state === 'interrupted' || js.state === 'completed';
  }

  function mapRustPhase(js) {
    if (jointFetchError) return { label: '状態不明（通信断）', state: 'error' };
    if (!js) return { label: '未開始', state: 'idle' };
    const deliv = js.delivery?.state;
    const stopCode = js.stopped?.code;
    if (deliv === 'blocked' || stopCode === 'delivery_unknown') {
      return { label: '配送不明', state: 'error' };
    }
    if (js.state === 'stopped') {
      const benign = stopCode === 'requested' || stopCode === 'replaced';
      return { label: '共同鑑賞停止', state: benign ? 'idle' : 'error' };
    }
    if (js.state === 'completed') {
      return { label: '共同鑑賞終了', state: 'ok' };
    }
    if (js.state === 'interrupted') {
      return { label: 'シーク中', state: 'warn' };
    }
    if (js.state === 'off') {
      return { label: '未開始', state: 'idle' };
    }
    if (js.state === 'active') {
      if (js.header_state === 'not_sent' || js.header_state === 'sending') {
        return { label: '共同鑑賞準備中', state: 'warn' };
      }
      if (deliv === 'awaiting_comment') {
        return { label: 'コメント送信中', state: js.adapter === 'muse' ? 'live' : 'ok' };
      }
      if (deliv === 'awaiting_ack' && js.adapter === 'muse') {
        return { label: 'Museの応答待ち', state: 'live' };
      }
      const vState = js.perception?.video?.state;
      const aState = js.perception?.audio?.state;
      if (vState === 'failed' || aState === 'failed') {
        return { label: '一部知覚停止', state: 'warn' };
      }
      const behind = Number(js.perception?.behind_s);
      if (Number.isFinite(behind) && behind >= 5) {
        return { label: '解析遅延', state: 'warn' };
      }
      return { label: '共同鑑賞中', state: js.adapter === 'muse' ? 'live' : 'ok' };
    }
    return { label: '状態不明', state: 'warn' };
  }

  function legacyPhaseState(view, r) {
    if (r?.error || String(view?.phase || '').includes('異常停止') || view?.phase === '知覚停止') return 'error';
    if (view?.phase === '準備中') return 'warn';
    if (r?.live && r?.active) return 'live';
    if (r?.active) return 'ok';
    return 'idle';
  }

  function formatTrackStatus(t) {
    if (!t || typeof t !== 'object') return '未取得';
    const base = TRACK_LABELS[t.state] || t.state || '未取得';
    if (t.state === 'running') {
      const ex = t.examined_ms != null ? displayTime(t.examined_ms) : '—';
      const se = t.settled_ms != null ? displayTime(t.settled_ms) : '—';
      return base + '（解析済 ' + ex + ' / 確定 ' + se + '）';
    }
    return base;
  }

  function renderDebugDetails(view, r) {
    const panel = $('debugPanel');
    const cards = $('positions');
    if (!cards || (panel && !panel.open)) return;
    cards.replaceChildren();

    if (coreMode === 'rust') {
      const js = jointState;
      const diagLog = $('diagLog');
      if (!js) {
        const card = document.createElement('div');
        const title = document.createElement('small');
        title.textContent = 'Core 状態';
        card.append(title, document.createTextNode(jointFetchError ? '取得失敗（通信断）' : '未開始 / 未取得'));
        cards.append(card);
        if (diagLog) diagLog.textContent = '診断ログなし';
        return;
      }
      const d = js.delivery || {};
      const g = js.governor || {};
      const p = js.perception || {};
      const dr = d.dropped || {};
      const last = d.last || null;
      const droppedSummary = d.dropped
        ? 'stale ' + (dr.stale ?? 0) + ' / crowded ' + (dr.crowded ?? 0) +
          ' / thinned ' + (dr.thinned ?? 0) + ' / seek ' + (dr.seek ?? 0) +
          ' / restarted ' + (dr.restarted ?? 0) + ' / withheld ' + (dr.withheld ?? 0) +
          ' (speech ' + (dr.speech ?? 0) + ')'
        : '未取得';
      const govDetail = g.level
        ? (GOV_LABELS[g.level] || g.level) + (g.cause ? '（原因: ' + g.cause + '）' : '')
        : '未取得';
      const values = {
        'Core 状態': jointFetchError ? '通信断（前回値: ' + js.state + '）' : (js.state || '未取得'),
        '接続方式': js.adapter === 'muse' ? 'Muse' : js.adapter === 'mock' ? 'Mock' : '未選択',
        '映像解析状態': formatTrackStatus(p.video),
        '音声解析状態': formatTrackStatus(p.audio),
        'GPU / CPU 経路': lastBackend || '未取得',
        'Governor 状態': govDetail,
        'CPU / メモリ / 温度': (g.cpu != null ? Math.round(g.cpu * 100) + '%' : '未取得') + ' / ' +
          (g.memory_kib != null ? Math.round(g.memory_kib / 1024) + ' MiB' : '未取得') + ' / ' +
          (g.celsius != null ? g.celsius.toFixed(1) + ' ℃' : '未取得'),
        '配送状態': (DELIVERY_LABELS[d.state] || d.state || '未取得') +
          (d.waiting_ms != null ? '（待ち ' + (d.waiting_ms / 1000).toFixed(1) + 's）' : ''),
        '未配送件数 / 最古遅れ': (d.pending ?? '未取得') + ' / ' +
          (d.oldest_ms != null ? (d.oldest_ms / 1000).toFixed(1) + ' 秒' : '未取得'),
        '配送 開始 / ACK / コメント受理': (d.started ?? 0) + ' / ' + (d.acknowledged ?? 0) + ' / ' + (d.accepted ?? 0),
        '配送不明理由': d.state === 'blocked'
          ? (last?.fault || js.stopped?.message || '配送結果不明')
          : (last?.fault || 'なし'),
        '解析遅延': p.behind_s != null ? Number(p.behind_s).toFixed(1) + ' 秒' : '未取得',
        '破棄内訳': droppedSummary,
        '送信先': js.target || (js.adapter === 'mock' ? 'Mock（外部送信なし）' : '未指定'),
        'Session Header 状態': js.header_state || '未取得',
        'コメント保持': (js.comments?.count ?? 0) + '件（送信待ち: ' + (js.comments?.queued ?? 0) + ' / 最新ID: ' + (js.comments?.latest_id ?? '—') + '）',
      };
      for (const [label, value] of Object.entries(values)) {
        const card = document.createElement('div');
        const title = document.createElement('small');
        title.textContent = label;
        card.append(title, document.createTextNode(String(value)));
        cards.append(card);
      }
      if (diagLog) {
        if (!diagEntries || !diagEntries.length) {
          diagLog.textContent = '診断イベントなし';
        } else {
          diagLog.textContent = diagEntries.map(e => {
            const det = e.detail === null || e.detail === undefined ? '' : ' ' + JSON.stringify(e.detail);
            return '[' + displayTime(e.at_ms) + '] ' + e.kind + det;
          }).join('\n');
        }
      }
      return;
    }

    if (!r) return;
    const values = {
      '解析開始': displayTime(r.start),
      '映像解析済み': displayTime(r.visual),
      '音声解析済み': displayTime(r.audio),
      'Playback Gate 公開可能区間': (r.allowed_ranges || []).map(x => x.map(displayTime).join('〜')).join(' / ') || '—',
      '視聴済み観測区間': (r.observed || []).map(x => x.map(displayTime).join('〜')).join(' / ') || '—',
      '最新送信 / ACK': displayTime(r.sent) + ' / ' + displayTime(r.ack),
      '応答待ち': r.busy ? '待機中' : 'なし',
      '知覚遅延 / 最大': ((r.lag || 0) / 1000).toFixed(1) + ' / ' + ((r.max_lag || 0) / 1000).toFixed(1) + ' 秒',
      '待機キュー / 公開可能': (r.queued ?? 0) + ' / ' + (r.eligible ?? 0),
      '送信 / ACK 件数': (r.count ?? 0) + ' / ' + (r.acks ?? 0),
      '送信先': r.side || view.approved_side || 'モック（外部送信なし）',
      '未確定バッチ': r.uncertain || 'なし'
    };
    for (const [label, value] of Object.entries(values)) {
      const card = document.createElement('div');
      const title = document.createElement('small');
      title.textContent = label;
      card.append(title, document.createTextNode(String(value)));
      cards.append(card);
    }
  }

  function renderQuarantineBox(fixedSide) {
    const box = $('quarantineBox');
    const lead = $('quarantineLead');
    const meta = $('quarantineMeta');
    const releaseArea = $('quarantineReleaseArea');
    const ackCheck = $('releaseAckCheck');
    const releaseBtn = $('releaseQuarantineBtn');
    const newSessionBtn = $('newSessionBtn');
    const errEl = $('quarantineError');
    if (!box || !meta || !lead || !releaseArea || !ackCheck || !releaseBtn) return;

    if (coreMode !== 'rust') {
      box.hidden = true;
      return;
    }

    const rawSide = $('side')?.value.trim() || '';
    const activeTarget = fixedSide || jointState?.target || (UUID.test(rawSide) ? rawSide : '');
    const tMatches = activeTarget && targetStatus && targetStatusUuid === activeTarget ? targetStatus : null;
    const isBlocked = sessionRetired || jointState?.delivery?.state === 'blocked' ||
      jointState?.stopped?.code === 'delivery_unknown';
    const isQuarantined = tMatches?.state === 'quarantined';
    const isInFlight = tMatches?.state === 'in_flight';
    const journalBroken = tMatches && tMatches.journal_usable === false;

    if (!isBlocked && !isQuarantined && !isInFlight && !journalBroken) {
      box.hidden = true;
      if (errEl) errEl.textContent = '';
      if (newSessionBtn) newSessionBtn.hidden = true;
      return;
    }

    box.hidden = false;
    const lines = [];
    if (journalBroken) {
      lead.textContent = '配送ジャーナルが利用できないため、Muse への送信および隔離解除を実行できません（Core の再起動が必要です）。';
    } else if (isQuarantined) {
      lead.textContent = 'Museへのメッセージが届いたか確認できませんでした。すでに届いている可能性があるため、自動再送を停止しています。';
    } else if (isInFlight) {
      lead.textContent = 'この送信先への以前の配送がまだ完了していない可能性があります。完了を確認できるまで開始・解除できません。';
    } else if (isBlocked && tMatches?.state === 'open') {
      lead.textContent = 'この宛先の隔離は解除済みです。自動での再開・再送は行わないため、新しいセッションを作成して送信先を再承認してください。';
    } else if (isBlocked) {
      lead.textContent = 'Museへのメッセージが届いたか確認できませんでした。すでに届いている可能性があるため、自動再送を停止しています。';
    }

    if (activeTarget) lines.push('対象宛先 UUID: ' + activeTarget);
    if (tMatches?.quarantine) {
      const q = tMatches.quarantine;
      lines.push('原因 BatchId: ' + (q.batch_id || '不明'));
      if (q.started_at) lines.push('開始時刻: ' + q.started_at);
      if (Array.isArray(q.kinds) && q.kinds.length) lines.push('種別: ' + q.kinds.join(', '));
      if (q.wait_ms > 0) {
        lines.push('解除待機残り: 約 ' + Math.ceil(q.wait_ms / 1000) + ' 秒（待機経過後に再確認してください）');
      }
    } else if (jointState?.delivery?.last?.batch_id && isBlocked) {
      lines.push('直近 BatchId: ' + jointState.delivery.last.batch_id);
    }
    if (isBlocked) {
      lines.push('注意: このセッションは隔離解除後も再開できません。新しいセッションを作成し、送信先を再承認してください。');
    }
    meta.textContent = lines.join('\n');

    releaseArea.hidden = !activeTarget;
    const canRelease = !releasing && isQuarantined && tMatches?.releasable === true &&
      tMatches?.journal_usable !== false && !!tMatches?.quarantine?.batch_id;
    ackCheck.disabled = !canRelease;
    if (!canRelease) ackCheck.checked = false;
    releaseBtn.disabled = !(canRelease && ackCheck.checked);
    releaseBtn.hidden = !isQuarantined && !journalBroken;

    const refreshBtn = $('refreshTargetBtn');
    if (refreshBtn) refreshBtn.disabled = targetCheckBusy || releasing;
    if (newSessionBtn) {
      newSessionBtn.hidden = !isBlocked || !s;
      newSessionBtn.disabled = changing || releasing;
    }
    if (errEl) errEl.textContent = quarantineError || targetCheckError || '';
  }

  function evaluateInput(view, r, running, fixedSide, trackValue) {
    const sideEl = $('side');
    const rawSide = sideEl ? sideEl.value.trim() : '';
    const effectiveSide = fixedSide || rawSide;
    if (running && (fixedSide || r?.live || jointState?.adapter === 'muse')) {
      return { mode: 'live', side: fixedSide || r?.side || jointState?.target, rawSide: effectiveSide, inputError: '', invalid: false };
    }
    if (effectiveSide !== '' && !UUID.test(effectiveSide)) {
      return {
        mode: 'invalid',
        side: null,
        rawSide: effectiveSide,
        inputError: '送信先サイドチャット UUID は小文字・ハイフン付きの36文字で入力してください（空欄でモックモード）。',
        invalid: true
      };
    }
    if (coreMode === 'loading') {
      return {
        mode: 'caps_loading',
        side: null,
        rawSide: effectiveSide,
        inputError: effectiveSide ? 'サーバー機能を確認中のため、完了まで Muse 送信を開始できません。' : '',
        invalid: false
      };
    }
    if (!isKnownCoreMode()) {
      return {
        mode: 'caps_error',
        side: null,
        rawSide: effectiveSide,
        inputError: capsError || 'サーバー機能を確認できないため共同鑑賞を開始できません。',
        invalid: false
      };
    }
    if (coreMode === 'rust' && jointState?.governor?.level === 'safestop') {
      return {
        mode: 'safestop',
        side: effectiveSide || null,
        rawSide: effectiveSide,
        inputError: 'ホスト負荷の安全停止（SafeStop）中のため共同鑑賞を開始できません。負荷が下がるまで待機してください。',
        invalid: false
      };
    }
    if (effectiveSide === '') {
      return { mode: 'mock', side: null, rawSide: effectiveSide, inputError: '', invalid: false };
    }
    if (coreMode === 'rust' && !isMuseAllowedByServer()) {
      return {
        mode: 'muse_disabled',
        side: null,
        rawSide: effectiveSide,
        inputError: 'このサーバーでは Muse への実送信が無効です（Mock のみ利用可）。UUID を空欄にすると Mock で開始できます。',
        invalid: false
      };
    }
    if (coreMode === 'rust') {
      const tMatches = targetStatusUuid === effectiveSide ? targetStatus : null;
      if (tMatches && tMatches.journal_usable === false) {
        return {
          mode: 'live_blocked',
          side: effectiveSide,
          rawSide: effectiveSide,
          inputError: '配送ジャーナルが利用できないため、Muse 送信を開始できません。',
          invalid: false
        };
      }
      if (tMatches && tMatches.state === 'quarantined') {
        return {
          mode: 'quarantined',
          side: effectiveSide,
          rawSide: effectiveSide,
          inputError: 'この宛先は前回の配送結果が不明なため隔離されています。下の案内を確認し、必要に応じて隔離を解除してください。',
          invalid: false
        };
      }
      if (tMatches && tMatches.state === 'in_flight') {
        return {
          mode: 'in_flight',
          side: effectiveSide,
          rawSide: effectiveSide,
          inputError: 'この宛先への以前の配送がまだ完了していない可能性があります。しばらく待ってから再確認してください。',
          invalid: false
        };
      }
      if (trackValue !== '0') {
        return {
          mode: 'live_blocked',
          side: null,
          rawSide: effectiveSide,
          inputError: '実機送信は音声 0 のみ対応しています。音声 0 に切り替えるか、Mock で開始するには UUID を空欄にしてください。',
          invalid: false
        };
      }
      if (!isTargetApprovedForSession(s?.session_id, effectiveSide)) {
        return {
          mode: 'needs_approval',
          side: effectiveSide,
          rawSide: effectiveSide,
          inputError: '',
          invalid: false
        };
      }
      return { mode: 'live_ready', side: effectiveSide, rawSide: effectiveSide, inputError: '', invalid: false };
    }

    if (coreMode === 'legacy') {
      // Legacy Python compatibility path
      if (view?.live_limit_reached) {
        return {
          mode: 'live_blocked',
          side: null,
          rawSide: effectiveSide,
          inputError: '実機送信枠（1回上限）が消費済みのため実機開始できません。モックで開始するには UUID を空欄にしてください。',
          invalid: false
        };
      }
      if (trackValue !== '0') {
        return {
          mode: 'live_blocked',
          side: null,
          rawSide: effectiveSide,
          inputError: '実機送信は音声 0 のみ対応しています。音声 0 に切り替えるか、モックで開始するには UUID を空欄にしてください。',
          invalid: false
        };
      }
      if (!isTargetApprovedForSession(s?.session_id, effectiveSide)) {
        return {
          mode: 'needs_approval',
          side: effectiveSide,
          rawSide: effectiveSide,
          inputError: '',
          invalid: false
        };
      }
      return { mode: 'live_ready', side: effectiveSide, rawSide: effectiveSide, inputError: '', invalid: false };
    }

    return {
      mode: 'caps_error',
      side: null,
      rawSide: effectiveSide,
      inputError: capsError || 'サーバー機能を確認できません。',
      invalid: false
    };
  }

  function applyConnBadge(connModeEl, check, running, r, view) {
    if (!connModeEl) return;
    const rustLive = jointState?.adapter === 'muse';
    if ((r?.live || rustLive) && running) {
      connModeEl.textContent = 'Muse 接続中';
      connModeEl.dataset.state = 'live';
    } else if ((!r?.live && !rustLive) && running) {
      connModeEl.textContent = 'Mock 稼働中';
      connModeEl.dataset.state = 'ok';
    } else if (check.mode === 'caps_loading') {
      connModeEl.textContent = '機能確認中';
      connModeEl.dataset.state = 'warn';
    } else if (check.mode === 'caps_error') {
      connModeEl.textContent = '機能未確認（開始不可）';
      connModeEl.dataset.state = 'error';
    } else if (check.mode === 'safestop') {
      connModeEl.textContent = '安全停止（高負荷）';
      connModeEl.dataset.state = 'error';
    } else if (check.mode === 'live_ready') {
      connModeEl.textContent = 'Muse 承認済み（未開始）';
      connModeEl.dataset.state = 'live';
    } else if (check.mode === 'needs_approval') {
      connModeEl.textContent = 'Muse（承認待ち）';
      connModeEl.dataset.state = 'warn';
    } else if (check.mode === 'live') {
      connModeEl.textContent = 'Muse 接続モード（宛先固定）';
      connModeEl.dataset.state = 'live';
    } else if (check.mode === 'quarantined') {
      connModeEl.textContent = 'Muse 宛先隔離中';
      connModeEl.dataset.state = 'error';
    } else if (check.mode === 'in_flight') {
      connModeEl.textContent = 'Muse 配送中';
      connModeEl.dataset.state = 'warn';
    } else if (check.mode === 'muse_disabled') {
      connModeEl.textContent = 'Muse 無効（Mockのみ）';
      connModeEl.dataset.state = 'warn';
    } else if (check.mode === 'live_blocked') {
      connModeEl.textContent = '実機送信不可';
      connModeEl.dataset.state = view?.live_limit_reached ? 'error' : 'warn';
    } else if (check.mode === 'invalid') {
      connModeEl.textContent = 'UUID 形式エラー';
      connModeEl.dataset.state = 'error';
    } else {
      connModeEl.textContent = coreMode === 'rust' ? 'Mock モード' : 'モックモード';
      connModeEl.dataset.state = 'idle';
    }
  }

  function updateApprovalControls(check, running, fixedSide) {
    const btn = $('approveTargetBtn');
    const statusEl = $('approvalStatus');
    if (!btn || !statusEl) return;
    statusEl.dataset.busy = targetCheckBusy ? 'true' : 'false';
    if (!isKnownCoreMode() || sessionRetired) {
      btn.hidden = true;
      statusEl.textContent = '';
      return;
    }
    if (check.mode === 'safestop') {
      btn.hidden = true;
      statusEl.textContent = '高負荷のため安全停止中です';
      statusEl.dataset.state = 'error';
      return;
    }
    if (coreMode === 'rust' && !isMuseAllowedByServer()) {
      btn.hidden = true;
      statusEl.textContent = check.rawSide ? 'サーバーで Muse 送信が無効です' : '';
      statusEl.dataset.state = 'warn';
      return;
    }
    if (fixedSide && running) {
      btn.hidden = true;
      statusEl.textContent = '宛先固定済み';
      statusEl.dataset.state = 'ok';
      return;
    }
    if (check.mode === 'needs_approval') {
      btn.hidden = false;
      btn.disabled = !s || running || changing || sessionRetired;
      statusEl.textContent = s ? '開始前に宛先を明示承認してください' : '先に動画を選択してから宛先を承認してください';
      statusEl.dataset.state = 'warn';
    } else if (check.mode === 'live_ready') {
      btn.hidden = false;
      btn.disabled = !s || running || changing || sessionRetired;
      statusEl.textContent = s ? '承認済み（このセッションで開始可能）' : '先に動画を選択してから宛先を承認してください';
      statusEl.dataset.state = 'ok';
    } else if (check.mode === 'quarantined') {
      btn.hidden = true;
      statusEl.textContent = '隔離解除が必要です';
      statusEl.dataset.state = 'error';
    } else if (check.mode === 'in_flight') {
      btn.hidden = true;
      statusEl.textContent = '以前の配送が完了するまで待機してください';
      statusEl.dataset.state = 'warn';
    } else {
      btn.hidden = true;
      statusEl.textContent = '';
      statusEl.dataset.state = 'idle';
    }
  }

  function showJoint() {
    if (isMonitor) return;
    const trackEl = $('track');
    const sideEl = $('side');
    const beginEl = $('begin');
    const stopEl = $('stop');
    const connModeEl = $('connMode');
    const phaseEl = $('phase');
    const modeEl = $('mode');
    const errorEl = $('jointError');
    const fileTrigger = $('fileTrigger');
    const modeSel = $('commentaryMode');
    const styleSel = $('commentaryStyle');
    const notifyChangeBtn = $('notifyContentChangeBtn');

    if (!s) {
      const check = evaluateInput(null, null, false, '', trackEl ? trackEl.value : '0');
      if (sideEl) {
        sideEl.disabled = changing;
        sideEl.setAttribute('aria-invalid', check.invalid ? 'true' : 'false');
      }
      if (fileTrigger) fileTrigger.disabled = false;
      if (beginEl) beginEl.disabled = true;
      if (stopEl) stopEl.disabled = true;
      if (notifyChangeBtn) notifyChangeBtn.hidden = true;
      applyConnBadge(connModeEl, check, false, null, null);
      updateApprovalControls(check, false, '');
      renderQuarantineBox('');
      if (modeEl) {
        if (coreMode === 'loading') {
          modeEl.textContent = 'サーバー機能を確認中…（動画の選択・再生は利用できます）';
        } else if (!isKnownCoreMode()) {
          modeEl.textContent = 'サーバー機能を確認できないため共同鑑賞を開始できません（動画の選択・再生は利用できます）';
        } else if (coreMode === 'rust' && !caps?.joint_available) {
          modeEl.textContent = 'このサーバーでは共同鑑賞機能が無効です';
        } else if (check.mode === 'needs_approval') {
          modeEl.textContent = 'Muse 接続モード（UUID形式OK・「送信先を承認」が必要）';
        } else if (check.mode === 'live_ready') {
          modeEl.textContent = 'Muse 接続モード（承認済み・動画を選択してください）';
        } else if (check.mode === 'muse_disabled') {
          modeEl.textContent = 'Muse 無効 · このサーバーは Mock のみ';
        } else if (check.mode === 'invalid') {
          modeEl.textContent = 'UUID 形式不正 · 共同鑑賞開始は無効';
        } else if (check.mode === 'live_blocked' || check.mode === 'quarantined' || check.mode === 'in_flight') {
          modeEl.textContent = '実機開始不可 · 宛先状態または条件を確認';
        } else {
          modeEl.textContent = (coreMode === 'rust' ? 'Mock' : 'モック') + ' · 外部送信なし（UUID 空欄）';
        }
      }
      if (errorEl) errorEl.textContent = capsError || check.inputError || commandError || targetCheckError || '';
      updateCommentComposerUI();
      return;
    }

    const view = s.view;
    const r = view.perception;
    if (selection !== s) {
      selection = s;
      if (view.approved_side && sideEl) sideEl.value = view.approved_side;
      commandError = '';
      if (trackEl) trackEl.value = '0';
      if (view.media_name) {
        selectedMediaMeta = {
          media_id: s.media_id,
          name: view.media_name,
          rel_dir: view.media_dir || '',
          audio_tracks: view.audio_tracks ?? 1,
          duration_ms: selectedMediaMeta?.duration_ms ?? null,
          width: selectedMediaMeta?.width ?? null,
          height: selectedMediaMeta?.height ?? null,
        };
        const fileNameEl = $('selectedFileName');
        if (fileNameEl) fileNameEl.textContent = view.media_name;
      }
    }

    const rust = coreMode === 'rust';
    const legacy = coreMode === 'legacy';
    const knownMode = rust || legacy;
    const rustRunning = isRustRunning(jointState);
    const running = rust ? rustRunning : (legacy ? !!(r?.active || r?.busy || view.phase === '準備中') : false);
    const fixedSide = view.approved_side || jointState?.target || (r?.live ? r.side : '');
    const audioTracks = view.audio_tracks ?? (s.media_id === 'm1' ? 2 : 1);

    if (fileTrigger) fileTrigger.disabled = running || changing;
    if (notifyChangeBtn) notifyChangeBtn.hidden = !(rust && rustRunning);

    if (trackEl) {
      if (trackEl.options && trackEl.options[1]) trackEl.options[1].disabled = audioTracks < 2;
      if (audioTracks < 2 && trackEl.value === '1') trackEl.value = '0';
      trackEl.disabled = running || !!fixedSide;
    }

    if (modeSel) modeSel.disabled = running || changing;
    if (styleSel) styleSel.disabled = running || changing;

    if (sideEl) {
      if (fixedSide && sideEl.value !== fixedSide) sideEl.value = fixedSide;
      sideEl.disabled = changing || running || !!fixedSide || sessionRetired;
    }

    const check = evaluateInput(view, r, running, fixedSide, trackEl ? trackEl.value : '0');
    if (sideEl) sideEl.setAttribute('aria-invalid', check.invalid ? 'true' : 'false');

    const rustBlocked = rust && (sessionRetired || !caps?.joint_available ||
      jointState?.governor?.level === 'safestop' ||
      jointState?.delivery?.state === 'blocked' || jointState?.stopped?.code === 'delivery_unknown');
    const canStart = knownMode && !changing && !running && !rustBlocked && videoState === 'ready' &&
      ['playing', 'pause'].includes(view.state) &&
      (check.mode === 'mock' || check.mode === 'live_ready');
    if (beginEl) {
      beginEl.disabled = !canStart;
      beginEl.textContent = '共同鑑賞開始';
    }
    const canStop = rust ? canStopRustJoint(jointState) : running;
    if (stopEl) stopEl.disabled = changing || !canStop;

    if (phaseEl) {
      if (rust) {
        const mapped = mapRustPhase(jointState);
        phaseEl.textContent = mapped.label;
        phaseEl.dataset.state = mapped.state;
      } else if (legacy) {
        phaseEl.textContent = view.phase;
        phaseEl.dataset.state = legacyPhaseState(view, r);
      } else if (coreMode === 'loading') {
        phaseEl.textContent = '機能確認中';
        phaseEl.dataset.state = 'idle';
      } else {
        phaseEl.textContent = '状態不明（通信断）';
        phaseEl.dataset.state = 'error';
      }
    }

    applyConnBadge(connModeEl, check, running, r, view);
    updateApprovalControls(check, running, fixedSide);
    renderQuarantineBox(fixedSide);

    if (modeEl) {
      const videoReady = videoState === 'ready' || videoState === 'init';
      if (rust) {
        let modeText;
        if (jointFetchError) modeText = 'Core 状態を取得できません（通信断）';
        else if (!caps?.joint_available) modeText = '共同鑑賞機能は無効です';
        else if (check.mode === 'safestop') modeText = '安全停止中（高負荷） · 負荷が下がるまで開始できません';
        else if (sessionRetired || jointState?.delivery?.state === 'blocked') modeText = '配送不明 · 新しいセッションを作成してください';
        else if (jointState?.state === 'interrupted') modeText = 'シーク中 · 再生再開後に自動復帰します';
        else if (running && jointState?.adapter === 'muse') modeText = 'Muse 接続中（連続共同鑑賞）';
        else if (running) modeText = 'Mock 稼働中 · 外部送信なし（連続共同鑑賞）';
        else if (check.mode === 'needs_approval') modeText = 'Muse 接続モード · 開始前に宛先を承認してください';
        else if (check.mode === 'live_ready') modeText = 'Muse 接続モード · 承認済み（開始可能）';
        else if (check.mode === 'live') modeText = 'Muse 接続モード（セッション宛先固定済み）';
        else if (check.mode === 'muse_disabled') modeText = 'Muse 無効 · このサーバーは Mock のみ';
        else if (check.mode === 'quarantined') modeText = '宛先隔離中 · 隔離解除が必要です';
        else if (check.mode === 'in_flight') modeText = '配送中 · 完了後に再確認してください';
        else if (check.mode === 'invalid') modeText = 'UUID 形式不正 · 共同鑑賞開始は無効';
        else modeText = 'Mock · 外部送信なし（UUID 空欄）';
        modeEl.textContent = modeText + (videoReady ? '' : '（動画を選択して再生可能にしてください）');
      } else if (legacy) {
        let modeText;
        if (view.phase === '準備中') modeText = '接続準備中';
        else if (r?.live && running) modeText = 'Muse 実機接続中';
        else if (!r?.live && running) modeText = 'モック稼働中 · 外部送信なし';
        else if (check.mode === 'needs_approval') modeText = 'Muse 接続モード · 開始前に宛先を承認してください';
        else if (check.mode === 'live_ready') modeText = 'Muse 接続モード（承認済み・開始可能／実在未確認）';
        else if (check.mode === 'live') modeText = 'Muse 接続モード（セッション宛先固定済み）';
        else if (check.mode === 'live_blocked') modeText = view.live_limit_reached ? '実機送信不可 · 送信枠消費済み' : '実機送信不可 · 音声トラック制約';
        else if (check.mode === 'invalid') modeText = 'UUID 形式不正 · 共同鑑賞開始は無効';
        else if (view.live_limit_reached) modeText = 'モック · 外部送信なし（実機送信枠は消費済み）';
        else modeText = 'モック · 外部送信なし（UUID 空欄）';
        modeEl.textContent = modeText + (videoReady ? '（次の整数秒から55秒間を解析）' : '（動画を選択して再生可能にしてください）');
      } else if (coreMode === 'loading') {
        modeEl.textContent = 'サーバー機能を確認中…（動画の再生は利用できます）';
      } else {
        modeEl.textContent = 'サーバー機能を確認できないため共同鑑賞を開始できません（動画の再生は利用できます）';
      }
    }

    if (errorEl) {
      let stoppedErr = '';
      if (rust && jointState?.stopped && !['requested', 'replaced'].includes(jointState.stopped.code)) {
        stoppedErr = jointState.stopped.message || '';
      }
      errorEl.textContent = capsError || jointFetchError || commandError || (rust ? stoppedErr : (legacy ? (r?.error || '') : '')) || check.inputError || targetCheckError || '';
    }

    if (legacy) {
      const roomKey = s.session_id + ':' + (view.generation ?? 0);
      renderComments(roomKey, r?.comments || []);
    }
    renderDebugDetails(view, r);
    updateCommentComposerUI();
  }

  function evaluateCommentComposer() {
    const visible = isCommentFeatureSupported();
    const inputEl = $('commentInput');
    const raw = inputEl ? toWellFormedText(inputEl.value) : '';
    const charCount = countCommentChars(raw);
    const normalized = normalizeCommentText(raw);
    const isEmpty = normalized === '';
    const isOverLimit = visible && charCount > userCommentCharLimit;
    const queued = Number(jointState?.comments?.queued) || 0;
    const hasMatchingPending = !!(
      pendingCommentReq &&
      s &&
      pendingCommentReq.sessionId === s.session_id &&
      pendingCommentReq.normalizedText === normalized
    );

    let note = '';
    let blockedReason = '';

    if (visible) {
      const blocked = sessionRetired ||
        jointState?.delivery?.state === 'blocked' ||
        jointState?.stopped?.code === 'delivery_unknown';
      const jState = jointState?.state;
      const rawSide = $('side')?.value.trim() || '';
      const museTargetInvalid = jointState?.adapter === 'muse' &&
        (!jointState.target || !UUID.test(jointState.target));

      if (!s) {
        blockedReason = '動画を選択して共同鑑賞を開始するとコメントを送信できます。';
      } else if (changing) {
        blockedReason = '共同鑑賞の状態を切り替え中のためコメントを送信できません。';
      } else if (blocked) {
        blockedReason = '配送結果が不明で停止中のためコメントを送信できません。';
      } else if (jointState?.governor?.level === 'safestop') {
        blockedReason = '安全停止（SafeStop）中のためコメントを送信できません。';
      } else if (jointFetchError) {
        blockedReason = 'サーバー状態を確認できないためコメントを送信できません。';
      } else if (!jState || jState === 'off') {
        blockedReason = (rawSide && UUID.test(rawSide) && !isTargetApprovedForSession(s.session_id, rawSide))
          ? '送信先を承認して共同鑑賞を開始するとコメントを送信できます。'
          : '共同鑑賞を開始するとコメントを送信できます。';
      } else if (jState === 'stopped') {
        blockedReason = '共同鑑賞が停止中のためコメントを送信できません。';
      } else if (!['active', 'interrupted', 'completed'].includes(jState)) {
        blockedReason = '現在の状態ではコメントを送信できません。';
      } else if (museTargetInvalid) {
        blockedReason = '送信先が未承認のためコメントを送信できません。';
      } else if (queued >= userCommentQueueLimit) {
        blockedReason = '送信待ちが上限（' + userCommentQueueLimit + '件）に達しています。しばらくお待ちください。';
      } else if (jState === 'interrupted') {
        note = 'シーク中です。送信待ちのコメントはシーク完了後に送られます。';
      } else if (jState === 'completed') {
        note = '視聴完了後もコメントを送信できます（停止すると送れません）。';
      }
    }

    const canSend = visible && !commentSending && !isEmpty && !isOverLimit && !blockedReason;

    return {
      visible,
      canSend,
      note: blockedReason || note,
      error: commentSubmitError || (isOverLimit ? '文字数上限（' + userCommentCharLimit + '文字）を超えています。' : ''),
      charCount,
      isOverLimit,
      isEmpty,
      normalized,
      hasMatchingPending,
    };
  }

  function updateCommentComposerUI() {
    const composer = $('commentComposer');
    if (!composer) return;
    const info = evaluateCommentComposer();
    composer.hidden = !info.visible;
    if (!info.visible) return;

    const countEl = $('commentCharCount');
    if (countEl) {
      const nextText = info.charCount + ' / ' + userCommentCharLimit;
      if (countEl.textContent !== nextText) countEl.textContent = nextText;
      const nextOver = info.isOverLimit ? 'true' : 'false';
      if (countEl.dataset.over !== nextOver) countEl.dataset.over = nextOver;
    }

    const inputEl = $('commentInput');
    if (inputEl) {
      // Never touch inputEl.value, focus, selection, or disabled during polls.
      const nextInvalid = info.isOverLimit ? 'true' : 'false';
      if (inputEl.getAttribute('aria-invalid') !== nextInvalid) {
        inputEl.setAttribute('aria-invalid', nextInvalid);
      }
    }

    const noteEl = $('commentStatusNote');
    if (noteEl) {
      const nextHidden = !info.note;
      if (noteEl.hidden !== nextHidden) noteEl.hidden = nextHidden;
      if (noteEl.textContent !== info.note) noteEl.textContent = info.note;
    }

    const errEl = $('commentError');
    if (errEl) {
      const nextHidden = !info.error;
      if (errEl.hidden !== nextHidden) errEl.hidden = nextHidden;
      if (errEl.textContent !== info.error) errEl.textContent = info.error;
    }

    const sendBtn = $('commentSend');
    if (sendBtn) {
      const nextDisabled = !info.canSend;
      if (sendBtn.disabled !== nextDisabled) sendBtn.disabled = nextDisabled;
      const nextLabel = commentSending ? '送信中…' : (info.hasMatchingPending ? '再確認して送信' : '送信');
      if (sendBtn.textContent !== nextLabel) sendBtn.textContent = nextLabel;
    }

    syncRestoreButtons();
  }

  async function submitUserComment() {
    if (!isCommentFeatureSupported() || commentSending || commentComposing || changing || jointFetchError) return;
    const inputEl = $('commentInput');
    if (!inputEl || !s) return;
    const info = evaluateCommentComposer();
    if (!info.canSend) {
      updateCommentComposerUI();
      return;
    }

    const sid = s.session_id;
    const raw = toWellFormedText(inputEl.value);
    const target = jointState?.adapter === 'muse' ? (jointState.target || null) : null;
    if (jointState?.adapter === 'muse' && (!target || !UUID.test(target))) {
      updateCommentComposerUI();
      return;
    }
    const reusePending = pendingCommentReq &&
      pendingCommentReq.sessionId === sid &&
      pendingCommentReq.target === target &&
      pendingCommentReq.normalizedText === info.normalized;
    const activeReq = reusePending
      ? pendingCommentReq
      : {
          sessionId: sid,
          target,
          requestId: generateRequestId(),
          rawText: raw,
          normalizedText: info.normalized,
        };

    const reqToken = commentSendGate.next();
    const sGen = sessionGen.current();
    commentSending = true;
    commentSubmitError = '';
    updateCommentComposerUI();

    try {
      await api('/api/joint/comment', {
        session_id: activeReq.sessionId,
        target: activeReq.target,
        request_id: activeReq.requestId,
        text: activeReq.rawText,
      }, 8000);
      if (!commentSendGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid) return;
      pendingCommentReq = null;
      commentSubmitError = '';
      if (toWellFormedText(inputEl.value) === activeReq.rawText) {
        inputEl.value = '';
      }
      // Do not advance commentCursor or commentRevision from the POST response.
      pollComments(sid);
      if (typeof inputEl.focus === 'function' && document.activeElement === $('commentSend')) {
        inputEl.focus();
      }
    } catch (err) {
      if (!commentSendGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid) return;
      if (err && err.status != null) {
        pendingCommentReq = null;
        commentSubmitError = formatApiError(err, 'コメントを送信できませんでした');
        if (['target_mismatch', 'not_running', 'delivery_unknown', 'comment_queue_full'].includes(err.code)) {
          pollJointNow();
        }
      } else {
        pendingCommentReq = activeReq;
        commentSubmitError = '受付を確認できません。もう一度送信すると同じ要求IDで確認します。';
      }
    } finally {
      if (commentSendGate.isCurrent(reqToken)) {
        commentSending = false;
        updateCommentComposerUI();
      }
    }
  }

  function setupCommentComposer() {
    const inputEl = $('commentInput');
    const sendBtn = $('commentSend');
    if (!inputEl || !sendBtn) return;

    inputEl.addEventListener('compositionstart', () => {
      commentComposing = true;
    });
    inputEl.addEventListener('compositionend', () => {
      commentComposing = false;
      updateCommentComposerUI();
    });
    inputEl.addEventListener('blur', () => {
      commentComposing = false;
    });
    inputEl.addEventListener('input', () => {
      if (pendingCommentReq) {
        const curNorm = normalizeCommentText(inputEl.value);
        if (curNorm !== pendingCommentReq.normalizedText) {
          pendingCommentReq = null;
          commentSubmitError = '';
        }
      } else if (commentSubmitError) {
        commentSubmitError = '';
      }
      updateCommentComposerUI();
    });
    inputEl.addEventListener('keydown', e => {
      if (e.key !== 'Escape' && typeof e.stopPropagation === 'function') {
        e.stopPropagation();
      }
      if (e.key === 'Enter' && e.ctrlKey && !e.altKey && !e.metaKey && !e.shiftKey) {
        if (commentComposing || e.isComposing || e.keyCode === 229) return;
        e.preventDefault();
        if (e.repeat) return;
        submitUserComment();
      }
    });
    inputEl.addEventListener('keyup', e => {
      if (e.key !== 'Escape' && typeof e.stopPropagation === 'function') {
        e.stopPropagation();
      }
    });
    inputEl.addEventListener('keypress', e => {
      if (e.key !== 'Escape' && typeof e.stopPropagation === 'function') {
        e.stopPropagation();
      }
    });
    sendBtn.addEventListener('click', () => submitUserComment());
  }

  async function fetchTargetStatus(uuid) {
    if (!isRustJointAvailable() || !isMuseAllowedByServer() || !UUID.test(uuid)) return;
    const reqToken = targetGate.next();
    const sGen = sessionGen.current();
    const sid = s?.session_id || null;
    targetCheckBusy = true;
    targetCheckError = '';
    showJoint();
    const isStillRelevant = () => {
      if (!targetGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return false;
      if ((s?.session_id || null) !== sid) return false;
      if (!isRustJointAvailable() || !isMuseAllowedByServer()) return false;
      const curRaw = $('side')?.value.trim() || '';
      const curFixed = s?.view?.approved_side || jointState?.target || '';
      return curRaw === uuid || curFixed === uuid;
    };
    try {
      const body = await api('/api/joint/targets/' + uuid);
      if (!isStillRelevant()) return;
      if (!body || typeof body !== 'object' || Array.isArray(body) || typeof body.state !== 'string') {
        targetStatus = null;
        targetStatusUuid = '';
        targetCheckError = '宛先状態の応答形式が不正です';
        return;
      }
      targetStatusUuid = uuid;
      targetStatus = body;
      targetCheckError = '';
    } catch (err) {
      if (!isStillRelevant()) return;
      targetCheckError = '宛先状態を確認できません: ' + formatApiError(err);
    } finally {
      if (targetGate.isCurrent(reqToken)) {
        targetCheckBusy = false;
        showJoint();
      }
    }
  }

  async function pollComments(sid) {
    if (!isRustJointAvailable() || !sid) return;
    if (commentFetchBusy) {
      commentPollQueued = true;
      return;
    }
    const reqToken = commentPollGate.next();
    const sGen = sessionGen.current();
    commentFetchBusy = true;
    commentPollQueued = false;
    let shouldRunAgain = false;
    try {
      const params = new URLSearchParams();
      if (commentCursor > 0) params.set('after', String(commentCursor));
      if (commentRevision > 0) params.set('since', String(commentRevision));
      const qs = params.toString();
      const path = '/api/joint/' + sid + '/comments' + (qs ? '?' + qs : '');
      const body = await api(path);
      if (!commentPollGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid || commentSessionId !== sid) return;
      appendIncrementalComments(body);
    } catch (err) {
      if (commentPollGate.isCurrent(reqToken) && sessionGen.isCurrent(sGen) &&
          err?.status === 404 && s && s.session_id === sid) {
        // Session not started or expired; ignore silently until joint state reports.
      }
    } finally {
      if (commentPollGate.isCurrent(reqToken)) {
        commentFetchBusy = false;
        if (commentPollQueued && sessionGen.isCurrent(sGen) && s && s.session_id === sid) {
          commentPollQueued = false;
          shouldRunAgain = true;
        }
      }
    }
    if (shouldRunAgain) {
      pollComments(sid);
    }
  }

  async function pollDiagnostics(sid) {
    const panel = $('debugPanel');
    if (!isRustJointAvailable() || !sid || !panel || !panel.open || diagFetchBusy) return;
    const now = Date.now();
    if (now - lastDiagFetchAt < 1800) return;
    const reqToken = diagPollGate.next();
    const sGen = sessionGen.current();
    lastDiagFetchAt = now;
    diagFetchBusy = true;
    try {
      const body = await api('/api/joint/' + sid + '/diagnostics');
      if (!diagPollGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid) return;
      const entries = Array.isArray(body.entries) ? body.entries : [];
      diagEntries = entries;
      for (let i = entries.length - 1; i >= 0; i--) {
        if (entries[i].kind === 'backend' && typeof entries[i].detail === 'string') {
          lastBackend = entries[i].detail;
          break;
        }
      }
      renderDebugDetails(s.view, s.view.perception);
    } catch (_) {
      // Keep diagnostics non-fatal.
    } finally {
      if (diagPollGate.isCurrent(reqToken)) diagFetchBusy = false;
    }
  }

  async function pollJointNow() {
    if (!isRustJointAvailable() || !s || jointFetchBusy) return;
    const reqToken = jointPollGate.next();
    const sGen = sessionGen.current();
    const sid = s.session_id;
    jointFetchBusy = true;
    try {
      const state = await api('/api/joint/' + sid);
      if (!jointPollGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid) return;
      const nowRunning = isRustRunning(state);
      if (wasJointRunning && !nowRunning) clearApproval();
      wasJointRunning = nowRunning;
      jointState = state;
      jointFetchError = '';
      if (state.delivery?.state === 'blocked' || state.stopped?.code === 'delivery_unknown') {
        sessionRetired = true;
        const qKey = sid + ':' + (state.target || '') + ':' + (state.delivery?.last?.batch_id || '');
        if (state.target && qKey !== lastQuarantineFetchKey) {
          lastQuarantineFetchKey = qKey;
          fetchTargetStatus(state.target);
        }
      }
      renderAutoMeta();
      await pollComments(sid);
      await pollDiagnostics(sid);
    } catch (err) {
      if (!jointPollGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid) return;
      jointFetchError = '共同鑑賞の状態を取得できません（通信断）: ' + formatApiError(err);
    } finally {
      if (jointPollGate.isCurrent(reqToken)) {
        jointFetchBusy = false;
        showJoint();
      }
    }
  }

  async function command(action) {
    if (!s || changing) return;
    if (!isKnownCoreMode()) {
      if (action === 'start') {
        commandError = capsError || 'サーバー機能を確認できないため共同鑑賞を開始できません。';
      }
      showJoint();
      return;
    }
    const ctx = s;
    const rawSide = $('side').value.trim();
    const fixedSide = ctx.view?.approved_side || jointState?.target || '';
    const effectiveSide = fixedSide || rawSide;
    const trackValue = $('track').value;
    const live = effectiveSide !== '';
    const rust = coreMode === 'rust';

    if (action === 'start') {
      if (videoState !== 'ready') {
        showJoint();
        return;
      }
      if (rust && !caps?.joint_available) {
        commandError = 'このサーバーでは共同鑑賞を利用できません。';
        showJoint();
        return;
      }
      if (rust && jointState?.governor?.level === 'safestop') {
        commandError = 'ホスト負荷の安全停止（SafeStop）中のため共同鑑賞を開始できません。';
        showJoint();
        return;
      }
      if (live) {
        if (!UUID.test(effectiveSide) || trackValue !== '0' || !isMuseAllowedByServer() || !isTargetApprovedForSession(ctx.session_id, effectiveSide)) {
          showJoint();
          return;
        }
        if (rust) {
          if (sessionRetired) {
            showJoint();
            return;
          }
          const tMatches = targetStatusUuid === effectiveSide ? targetStatus : null;
          if (tMatches && (tMatches.state === 'quarantined' || tMatches.state === 'in_flight' || tMatches.journal_usable === false)) {
            showJoint();
            return;
          }
        } else if (ctx.view?.live_limit_reached) {
          showJoint();
          return;
        }
      }
    }

    const approvedForRequest = action === 'start' && live && isTargetApprovedForSession(ctx.session_id, effectiveSide);
    if (action === 'start' && live && !approvedForRequest) {
      showJoint();
      return;
    }

    const reqToken = commandGate.next();
    const sGen = sessionGen.current();
    jointPollGate.invalidate();
    jointFetchBusy = false;
    changing = true;
    commandError = '';
    showJoint();
    try {
      let payload;
      if (rust && action === 'stop') {
        payload = { session_id: ctx.session_id, action: 'stop' };
      } else if (rust && action === 'start') {
        payload = {
          action: 'start',
          session_id: ctx.session_id,
          epoch: ctx.epoch,
          track: Number(trackValue),
          live,
          side: live ? effectiveSide : null,
          approved: approvedForRequest,
        };
        const viewCtx = buildContextPayload();
        if (hasCustomContext(viewCtx)) payload.context = viewCtx;
      } else {
        payload = {
          action,
          session_id: ctx.session_id,
          epoch: ctx.epoch,
          track: Number(trackValue),
          live,
          side: live ? effectiveSide : null,
          approved: approvedForRequest,
        };
      }
      const view = await api('/api/joint', payload);
      if (!commandGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen) || ctx !== s) return;
      ctx.view = view;
      if (action === 'stop') {
        clearApproval();
        wasJointRunning = false;
        invalidatePreview();
        contentChangeGate.invalidate();
      } else if (action === 'start') {
        wasJointRunning = true;
        invalidatePreview();
      }
      if (rust) {
        await pollJointNow();
        const afterStopTarget = action === 'stop' ? (jointState?.target || fixedSide) : '';
        if (afterStopTarget && isRustJointAvailable() && isMuseAllowedByServer() && UUID.test(afterStopTarget)) {
          fetchTargetStatus(afterStopTarget);
        }
      }
    } catch (e) {
      if (!commandGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen) || ctx !== s) return;
      commandError = '操作失敗: ' + formatApiError(e);
      if (rust && e.code === 'target_quarantined' && live) {
        clearApproval();
        await fetchTargetStatus(effectiveSide);
      } else if (rust && e.code === 'delivery_unknown') {
        sessionRetired = true;
        if (live) await fetchTargetStatus(effectiveSide);
      } else if (rust && e.code === 'target_in_flight' && live) {
        await fetchTargetStatus(effectiveSide);
      }
    } finally {
      if (commandGate.isCurrent(reqToken)) {
        changing = false;
        showJoint();
      }
    }
  }

  async function releaseQuarantine() {
    const rawSide = $('side')?.value.trim() || '';
    const activeTarget = jointState?.target || (UUID.test(rawSide) ? rawSide : '');
    const tMatches = activeTarget && targetStatusUuid === activeTarget ? targetStatus : null;
    const batchId = tMatches?.quarantine?.batch_id;
    const ackCheck = $('releaseAckCheck');
    if (releasing || !activeTarget || !batchId || !ackCheck?.checked) return;

    const reqToken = releaseGate.next();
    const sGen = sessionGen.current();
    const sid = s?.session_id || null;
    const isStillRelevant = () => {
      if (!releaseGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return false;
      if ((s?.session_id || null) !== sid) return false;
      const curRaw = $('side')?.value.trim() || '';
      const curTarget = jointState?.target || (UUID.test(curRaw) ? curRaw : '');
      return curTarget === activeTarget;
    };

    releasing = true;
    quarantineError = '';
    showJoint();
    try {
      const updated = await api('/api/joint/targets/release', {
        target: activeTarget,
        batch_id: batchId,
        acknowledged: true,
      });
      if (!isStillRelevant()) return;
      targetStatusUuid = activeTarget;
      targetStatus = updated;
      clearApproval();
      if (ackCheck) ackCheck.checked = false;
      // Do NOT auto-restart or auto-send after release.
      commandError = '隔離を解除しました。自動で再開・再送はしません。' +
        (sessionRetired ? '「新しいセッションを作成」し、送信先を再承認してください。' : '改めて送信先を承認して開始してください。');
    } catch (err) {
      if (!isStillRelevant()) return;
      quarantineError = '隔離解除に失敗しました: ' + formatApiError(err);
      if (err.code === 'not_quarantined' || err.code === 'target_in_flight') {
        await fetchTargetStatus(activeTarget);
      }
    } finally {
      if (releaseGate.isCurrent(reqToken)) {
        releasing = false;
        showJoint();
      }
    }
  }

  // --- Shared Modal Focus Control ---
  function setMainInert(inert) {
    const main = $('appMain');
    if (!main) return;
    main.inert = inert;
    if (inert) main.setAttribute('aria-hidden', 'true');
    else main.removeAttribute('aria-hidden');
  }

  // --- Work Info & Session Header Preview Modal ---
  function openWorkInfoModal() {
    if (isMonitor || coreMode === 'legacy') return;
    const modal = $('workInfoModal');
    if (!modal) return;
    activeModalRestore = document.activeElement || $('workInfoBtn');
    workInfoOpen = true;
    modal.hidden = false;
    setMainInert(true);
    const errEl = $('workInfoError');
    if (errEl) errEl.textContent = '';
    const stEl = $('workInfoStatus');
    if (stEl) stEl.textContent = '';
    const diffEl = $('previewDiffNotice');
    if (diffEl) {
      const diffs = jointState?.preview_differences;
      if (Array.isArray(diffs) && diffs.length) {
        diffEl.textContent = 'プレビュー時と開始時の差分: ' + diffs.join(', ');
        diffEl.hidden = false;
      } else {
        diffEl.textContent = '';
        diffEl.hidden = true;
      }
    }
    renderAutoMeta();
    const first = $('workViewingId');
    if (first && first.focus) first.focus();
  }

  function closeWorkInfoModal() {
    const modal = $('workInfoModal');
    if (!modal) return;
    invalidatePreview();
    workInfoOpen = false;
    modal.hidden = true;
    if (!browseState.open && !approvalModalOpen) setMainInert(false);
    if (activeModalRestore && typeof activeModalRestore.focus === 'function') {
      activeModalRestore.focus();
    }
    activeModalRestore = null;
  }

  async function requestHeaderPreview() {
    const errEl = $('workInfoError');
    const stEl = $('workInfoStatus');
    const preEl = $('headerPreview');
    if (errEl) errEl.textContent = '';
    if (stEl) stEl.textContent = '';
    if (!s) {
      if (errEl) errEl.textContent = 'プレビューには先に動画を選択してください。';
      return;
    }
    const reqToken = previewGate.next();
    const sGen = sessionGen.current();
    const sid = s.session_id;
    try {
      const body = await api('/api/joint/preview', {
        session_id: sid,
        context: buildContextPayload(),
      });
      if (!previewGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid) return;
      previewHeader = body.header || null;
      if (preEl) {
        preEl.textContent = JSON.stringify(body.header, null, 2);
        preEl.hidden = false;
      }
      if (stEl) {
        stEl.textContent = 'プレビューを取得しました（何も送信していません）。';
      }
      renderAutoMeta();
    } catch (err) {
      if (!previewGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid) return;
      if (errEl) errEl.textContent = formatApiError(err, 'プレビュー取得に失敗しました');
    }
  }

  async function notifyContentChange() {
    const errEl = $('workInfoError');
    const stEl = $('workInfoStatus');
    if (errEl) errEl.textContent = '';
    if (stEl) stEl.textContent = '';
    if (!s || !isRustRunning(jointState)) {
      if (errEl) errEl.textContent = '共同鑑賞の稼働中のみ番組変更を通知できます。';
      return;
    }
    const reqToken = contentChangeGate.next();
    const sGen = sessionGen.current();
    const sid = s.session_id;
    try {
      const state = await api('/api/joint/content', {
        session_id: sid,
        work: buildWorkPayload(),
      });
      if (!contentChangeGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid) return;
      jointState = state;
      if (stEl) stEl.textContent = '番組変更を通知しました（次回の配送に含まれます）。';
      renderAutoMeta();
      showJoint();
    } catch (err) {
      if (!contentChangeGate.isCurrent(reqToken) || !sessionGen.isCurrent(sGen)) return;
      if (!s || s.session_id !== sid) return;
      if (errEl) errEl.textContent = formatApiError(err, '番組変更の通知に失敗しました');
    }
  }

  function setupWorkInfoModal() {
    const openBtn = $('workInfoBtn');
    const modal = $('workInfoModal');
    if (!openBtn || !modal) return;
    openBtn.addEventListener('click', openWorkInfoModal);
    $('workInfoClose')?.addEventListener('click', closeWorkInfoModal);
    $('workInfoDoneBtn')?.addEventListener('click', closeWorkInfoModal);
    $('previewHeaderBtn')?.addEventListener('click', requestHeaderPreview);
    $('notifyContentChangeBtn')?.addEventListener('click', notifyContentChange);
    $('resetWorkInfoBtn')?.addEventListener('click', () => {
      resetWorkInfoFields(selectedMediaMeta);
    });
    for (const id of ['workViewingId', 'workTitle', 'workEpisode', 'workBroadcastDate', 'workGenre', 'workKind', 'traitPip', 'traitCaptions', 'traitAudioDesc']) {
      const el = $(id);
      if (!el) continue;
      el.addEventListener(id === 'workGenre' || id === 'workKind' || id.startsWith('trait') ? 'change' : 'input', () => {
        if (id === 'workViewingId') viewingIdEdited = true;
        invalidatePreview();
      });
    }
    modal.addEventListener('click', e => {
      if (e.target === modal) closeWorkInfoModal();
    });
  }

  // --- Muse Target Approval Modal ---
  function openApprovalModal() {
    const rawSide = $('side')?.value.trim() || '';
    const effectiveSide = s?.view?.approved_side || jointState?.target || rawSide;
    const trackValue = $('track')?.value || '0';
    if (!s || !s.session_id || !isKnownCoreMode() || !isMuseAllowedByServer() || !UUID.test(effectiveSide) || sessionRetired || trackValue !== '0') return;
    if (coreMode === 'rust') {
      if (jointState?.governor?.level === 'safestop') return;
      const tMatches = targetStatusUuid === effectiveSide ? targetStatus : null;
      if (tMatches && (tMatches.state === 'quarantined' || tMatches.state === 'in_flight' || tMatches.journal_usable === false)) return;
    } else if (s.view?.live_limit_reached) {
      return;
    }
    const modal = $('approvalModal');
    const targetCode = $('approvalTargetUuid');
    const check = $('approvalConfirmCheck');
    const confirmBtn = $('confirmApproveBtn');
    if (!modal || !targetCode || !check || !confirmBtn) return;
    activeModalRestore = document.activeElement || $('approveTargetBtn');
    approvalModalTarget = effectiveSide;
    approvalModalSessionId = s.session_id;
    targetCode.textContent = effectiveSide;
    check.checked = false;
    confirmBtn.disabled = true;
    approvalModalOpen = true;
    modal.hidden = false;
    setMainInert(true);
    if (check.focus) check.focus();
  }

  function closeApprovalModal() {
    const modal = $('approvalModal');
    if (!modal) return;
    approvalModalOpen = false;
    approvalModalTarget = null;
    approvalModalSessionId = null;
    modal.hidden = true;
    if (!browseState.open && !workInfoOpen) setMainInert(false);
    if (activeModalRestore && typeof activeModalRestore.focus === 'function') {
      activeModalRestore.focus();
    }
    activeModalRestore = null;
  }

  function setupApprovalModal() {
    const openBtn = $('approveTargetBtn');
    const modal = $('approvalModal');
    if (!openBtn || !modal) return;
    openBtn.addEventListener('click', openApprovalModal);
    $('approvalModalClose')?.addEventListener('click', closeApprovalModal);
    $('cancelApproveBtn')?.addEventListener('click', closeApprovalModal);
    $('approvalConfirmCheck')?.addEventListener('change', e => {
      const confirmBtn = $('confirmApproveBtn');
      if (confirmBtn) confirmBtn.disabled = !e.target.checked;
    });
    $('confirmApproveBtn')?.addEventListener('click', () => {
      const rawSide = $('side')?.value.trim() || '';
      const check = $('approvalConfirmCheck');
      if (s && s.session_id === approvalModalSessionId && rawSide === approvalModalTarget &&
          isKnownCoreMode() && isMuseAllowedByServer() && UUID.test(rawSide) && check?.checked) {
        approvedTarget = rawSide;
        approvedSessionId = s.session_id;
        closeApprovalModal();
        showJoint();
      }
    });
    modal.addEventListener('click', e => {
      if (e.target === modal) closeApprovalModal();
    });
  }

  // --- Video File Selector Modal ---
  function setModalError(msg) {
    const el = $('modalError');
    if (el) el.textContent = msg || '';
  }

  function clearRowSelection() {
    if (browseState.selectedRowEl) {
      browseState.selectedRowEl.setAttribute('aria-selected', 'false');
      browseState.selectedRowEl = null;
    }
    browseState.selectedRelPath = null;
    const confirmBtn = $('confirmSelect');
    if (confirmBtn) confirmBtn.disabled = true;
  }

  function selectRow(rowEl, relPath) {
    if (browseState.selectedRowEl && browseState.selectedRowEl !== rowEl) {
      browseState.selectedRowEl.setAttribute('aria-selected', 'false');
    }
    browseState.selectedRowEl = rowEl;
    browseState.selectedRelPath = relPath;
    rowEl.setAttribute('aria-selected', 'true');
    const confirmBtn = $('confirmSelect');
    if (confirmBtn) confirmBtn.disabled = browseState.selecting;
  }

  function renderBreadcrumbs(crumbs) {
    const box = $('dirBreadcrumbs');
    if (!box) return;
    box.replaceChildren();
    const list = Array.isArray(crumbs) ? crumbs : [{ name: '公開ルート', rel_dir: '' }];
    list.forEach((crumb, idx) => {
      if (idx > 0) {
        const sep = document.createElement('span');
        sep.className = 'crumb-sep';
        sep.textContent = '/';
        box.append(sep);
      }
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'crumb-btn';
      btn.textContent = crumb.name;
      if (idx === list.length - 1) btn.setAttribute('aria-current', 'page');
      btn.addEventListener('click', () => {
        browseState.dir = crumb.rel_dir || '';
        browseState.page = 1;
        fetchBrowse();
      });
      box.append(btn);
    });
  }

  function renderFolders(folders) {
    const box = $('folderList');
    if (!box) return;
    box.replaceChildren();
    for (const f of (folders || [])) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'folder-btn';
      btn.textContent = '[フォルダ] ' + sanitizeText(f.name);
      btn.addEventListener('click', () => {
        browseState.dir = f.rel_dir;
        browseState.page = 1;
        fetchBrowse();
      });
      box.append(btn);
    }
  }

  function renderFileRows(items) {
    const body = $('fileListBody');
    if (!body) return;
    clearRowSelection();
    body.replaceChildren();
    if (!items || !items.length) {
      const tr = document.createElement('tr');
      tr.className = 'file-empty-row';
      const td = document.createElement('td');
      td.colSpan = 4;
      td.textContent = browseState.q.trim()
        ? '条件に一致する動画ファイルが見つかりません。'
        : 'このフォルダには MP4 ファイルがありません。';
      tr.append(td);
      body.append(tr);
      return;
    }

    for (const item of items) {
      const tr = document.createElement('tr');
      tr.className = 'file-row';
      tr.setAttribute('aria-selected', 'false');
      tr.tabIndex = 0;

      const nameTd = document.createElement('td');
      nameTd.className = 'file-name-cell';
      nameTd.textContent = sanitizeText(item.name);

      const dirTd = document.createElement('td');
      dirTd.className = 'file-dir-cell';
      dirTd.textContent = item.rel_dir ? sanitizeText(item.rel_dir) : '/';

      const timeTd = document.createElement('td');
      timeTd.className = 'file-time-cell';
      timeTd.textContent = formatDate(item.mtime_ms);

      const sizeTd = document.createElement('td');
      sizeTd.className = 'num';
      sizeTd.textContent = formatBytes(item.size);

      tr.append(nameTd, dirTd, timeTd, sizeTd);
      tr.addEventListener('click', () => selectRow(tr, item.rel_path));
      tr.addEventListener('dblclick', () => {
        selectRow(tr, item.rel_path);
        confirmFileSelection();
      });
      tr.addEventListener('keydown', e => {
        if (e.key === 'Enter') {
          selectRow(tr, item.rel_path);
          confirmFileSelection();
          e.preventDefault();
        }
      });
      body.append(tr);
    }
  }

  const SORT_COLUMNS = [
    { key: 'name', thId: 'thSortName', btnId: 'sortName', indId: 'indSortName' },
    { key: 'dir', thId: 'thSortDir', btnId: 'sortDir', indId: 'indSortDir' },
    { key: 'mtime', thId: 'thSortMtime', btnId: 'sortMtime', indId: 'indSortMtime' },
    { key: 'size', thId: 'thSortSize', btnId: 'sortSize', indId: 'indSortSize' },
  ];

  function updateSortHeaders() {
    for (const col of SORT_COLUMNS) {
      const th = $(col.thId);
      const ind = $(col.indId);
      const active = browseState.sort === col.key;
      if (th) {
        th.setAttribute('aria-sort', active ? (browseState.order === 'asc' ? 'ascending' : 'descending') : 'none');
      }
      if (ind) {
        ind.textContent = active ? (browseState.order === 'asc' ? '▲' : '▼') : '';
      }
    }
  }

  function toggleSort(key) {
    if (browseState.sort === key) {
      browseState.order = browseState.order === 'asc' ? 'desc' : 'asc';
    } else {
      browseState.sort = key;
      browseState.order = (key === 'mtime' || key === 'size') ? 'desc' : 'asc';
    }
    browseState.page = 1;
    updateSortHeaders();
    fetchBrowse();
  }

  function buildBrowseUrl() {
    const params = new URLSearchParams();
    params.set('dir', browseState.dir);
    params.set('q', browseState.q);
    params.set('recursive', browseState.recursive ? '1' : '0');
    params.set('sort', browseState.sort);
    params.set('order', browseState.order);
    params.set('page', String(browseState.page));
    params.set('page_size', String(PAGE_SIZE));
    return '/api/media/browse?' + params.toString();
  }

  async function fetchBrowse() {
    if (browseState.abort) browseState.abort.abort();
    const ctrl = typeof AbortController === 'function' ? new AbortController() : null;
    browseState.abort = ctrl;
    setModalError('');
    const summaryEl = $('resultSummary');
    if (summaryEl) summaryEl.textContent = '探索中…';

    try {
      const opts = ctrl ? { signal: ctrl.signal } : {};
      const r = await fetch(buildBrowseUrl(), opts);
      let body = null;
      try { body = await r.json(); } catch (_) {}
      if (browseState.abort !== ctrl) return;
      if (!r.ok) {
        const msg = body && typeof body.error === 'string' ? body.error : ('HTTP ' + r.status);
        setModalError(msg);
        renderFileRows([]);
        if (summaryEl) summaryEl.textContent = '取得失敗';
        return;
      }
      browseState.dir = body.current_dir || '';
      browseState.sort = body.sort || browseState.sort;
      browseState.order = body.order || browseState.order;
      browseState.page = body.page || 1;
      browseState.totalPages = body.total_pages || 1;
      updateSortHeaders();

      const parentBtn = $('parentDirBtn');
      if (parentBtn) {
        parentBtn.disabled = body.parent_dir === null || body.parent_dir === undefined;
        parentBtn.dataset.parentDir = body.parent_dir || '';
      }
      renderBreadcrumbs(body.breadcrumbs);
      renderFolders(body.folders);
      renderFileRows(body.items);

      if (summaryEl) {
        let text = body.total + ' 件';
        if (body.truncated) text += '（探索上限に達したため一部のみ表示）';
        if (body.skipped_dirs > 0) text += '（権限不足フォルダ ' + body.skipped_dirs + ' 件をスキップ）';
        summaryEl.textContent = text;
      }
      const pageInfo = $('pageInfo');
      if (pageInfo) pageInfo.textContent = browseState.page + ' / ' + browseState.totalPages;
      const prevBtn = $('prevPage');
      const nextBtn = $('nextPage');
      if (prevBtn) prevBtn.disabled = browseState.page <= 1;
      if (nextBtn) nextBtn.disabled = browseState.page >= browseState.totalPages;
    } catch (err) {
      if (err && err.name === 'AbortError') return;
      setModalError('一覧の取得に失敗しました: ' + String(err));
    }
  }

  function openFileModal() {
    if (isMonitor) return;
    const modal = $('fileModal');
    if (!modal) return;
    browseState.restoreFocus = document.activeElement || $('fileTrigger');
    browseState.open = true;
    modal.hidden = false;
    setMainInert(true);
    const filterEl = $('fileFilter');
    if (filterEl && filterEl.focus) filterEl.focus();
    fetchBrowse();
  }

  function closeFileModal() {
    const modal = $('fileModal');
    if (!modal) return;
    if (browseState.filterTimer) {
      clearTimeout(browseState.filterTimer);
      browseState.filterTimer = null;
    }
    if (browseState.abort) {
      browseState.abort.abort();
      browseState.abort = null;
    }
    browseState.open = false;
    modal.hidden = true;
    if (!workInfoOpen && !approvalModalOpen) setMainInert(false);
    setModalError('');
    if (browseState.restoreFocus && typeof browseState.restoreFocus.focus === 'function') {
      browseState.restoreFocus.focus();
    }
    browseState.restoreFocus = null;
  }

  async function confirmFileSelection() {
    if (!browseState.selectedRelPath || browseState.selecting) return;
    browseState.selecting = true;
    const confirmBtn = $('confirmSelect');
    if (confirmBtn) confirmBtn.disabled = true;
    setModalError('');
    try {
      const meta = await api('/api/media/select', { rel_path: browseState.selectedRelPath });
      closeFileModal();
      if (typeof window.loadMediaSession === 'function') {
        await window.loadMediaSession(meta.media_id, meta);
      }
    } catch (err) {
      setModalError('動画を選択できません: ' + String(err));
    } finally {
      browseState.selecting = false;
      if (confirmBtn) confirmBtn.disabled = !browseState.selectedRelPath;
    }
  }

  function setupFileSelector() {
    const trigger = $('fileTrigger');
    const modal = $('fileModal');
    if (!trigger || !modal) return;

    trigger.addEventListener('click', () => {
      if (!trigger.disabled) openFileModal();
    });
    const closeBtn = $('fileModalClose');
    if (closeBtn) closeBtn.addEventListener('click', closeFileModal);
    const cancelBtn = $('cancelSelect');
    if (cancelBtn) cancelBtn.addEventListener('click', closeFileModal);
    const confirmBtn = $('confirmSelect');
    if (confirmBtn) confirmBtn.addEventListener('click', confirmFileSelection);
    const rescanBtn = $('rescanBtn');
    if (rescanBtn) rescanBtn.addEventListener('click', () => fetchBrowse());
    const parentBtn = $('parentDirBtn');
    if (parentBtn) {
      parentBtn.addEventListener('click', () => {
        if (parentBtn.disabled) return;
        browseState.dir = parentBtn.dataset.parentDir || '';
        browseState.page = 1;
        fetchBrowse();
      });
    }
    const filterEl = $('fileFilter');
    if (filterEl) {
      filterEl.addEventListener('input', () => {
        browseState.q = filterEl.value;
        browseState.page = 1;
        if (browseState.filterTimer) clearTimeout(browseState.filterTimer);
        browseState.filterTimer = setTimeout(() => {
          browseState.filterTimer = null;
          fetchBrowse();
        }, 180);
      });
    }
    const recEl = $('recursiveSearch');
    if (recEl) {
      recEl.addEventListener('change', () => {
        browseState.recursive = !!recEl.checked;
        browseState.page = 1;
        fetchBrowse();
      });
    }
    for (const col of SORT_COLUMNS) {
      const btn = $(col.btnId);
      if (btn) btn.addEventListener('click', () => toggleSort(col.key));
    }
    updateSortHeaders();
    const prevBtn = $('prevPage');
    if (prevBtn) {
      prevBtn.addEventListener('click', () => {
        if (browseState.page > 1) {
          browseState.page -= 1;
          fetchBrowse();
        }
      });
    }
    const nextBtn = $('nextPage');
    if (nextBtn) {
      nextBtn.addEventListener('click', () => {
        if (browseState.page < browseState.totalPages) {
          browseState.page += 1;
          fetchBrowse();
        }
      });
    }
    modal.addEventListener('click', e => {
      if (e.target === modal) closeFileModal();
    });
  }

  function applySplit(pct) {
    const stage = $('stage');
    const splitter = $('splitter');
    currentSplit = Math.max(MIN_SPLIT, Math.min(MAX_SPLIT, Math.round(pct * 10) / 10));
    if (stage) stage.style.setProperty('--left-pct', currentSplit + '%');
    if (splitter) splitter.setAttribute('aria-valuenow', String(Math.round(currentSplit)));
  }

  function setupSplitter() {
    const splitter = $('splitter');
    const stage = $('stage');
    if (!splitter || !stage) return;
    let dragging = false;

    const updateFromClientX = clientX => {
      const rect = stage.getBoundingClientRect();
      if (!rect || !rect.width) return;
      applySplit(((clientX - rect.left) / rect.width) * 100);
    };

    splitter.addEventListener('pointerdown', e => {
      dragging = true;
      stage.classList.add('resizing');
      if (splitter.setPointerCapture) splitter.setPointerCapture(e.pointerId);
      updateFromClientX(e.clientX);
      e.preventDefault();
    });
    splitter.addEventListener('pointermove', e => {
      if (!dragging) return;
      updateFromClientX(e.clientX);
    });
    const endDrag = e => {
      if (!dragging) return;
      dragging = false;
      stage.classList.remove('resizing');
      if (e && e.pointerId != null && splitter.releasePointerCapture) {
        try { splitter.releasePointerCapture(e.pointerId); } catch (_) {}
      }
    };
    splitter.addEventListener('pointerup', endDrag);
    splitter.addEventListener('pointercancel', endDrag);
    splitter.addEventListener('dblclick', () => applySplit(DEFAULT_SPLIT));
    splitter.addEventListener('keydown', e => {
      if (e.key === 'ArrowLeft') { applySplit(currentSplit - 2); e.preventDefault(); }
      else if (e.key === 'ArrowRight') { applySplit(currentSplit + 2); e.preventDefault(); }
      else if (e.key === 'Home') { applySplit(DEFAULT_SPLIT); e.preventDefault(); }
    });
  }

  window.addEventListener('keydown', e => {
    if (e.key !== 'Escape') return;
    if (approvalModalOpen) { closeApprovalModal(); e.preventDefault(); }
    else if (workInfoOpen) { closeWorkInfoModal(); e.preventDefault(); }
    else if (browseState.open) { closeFileModal(); e.preventDefault(); }
  });

  const commentsEl = $('comments');
  if (commentsEl) {
    commentsEl.addEventListener('scroll', () => {
      followComments = isNearBottom(commentsEl);
      if (followComments) unseenCount = 0;
      updateJumpButton();
    });
  }

  const jumpBtn = $('jumpLatest');
  if (jumpBtn && commentsEl) {
    jumpBtn.addEventListener('click', () => {
      commentsEl.scrollTop = commentsEl.scrollHeight;
      followComments = true;
      unseenCount = 0;
      updateJumpButton();
    });
  }

  const debugPanel = $('debugPanel');
  if (debugPanel) {
    debugPanel.addEventListener('toggle', () => {
      if (debugPanel.open && s) {
        renderDebugDetails(s.view, s.view.perception);
        if (isRustJointAvailable()) {
          lastDiagFetchAt = 0;
          pollDiagnostics(s.session_id);
        }
      }
    });
  }

  $('releaseAckCheck')?.addEventListener('change', () => showJoint());
  $('releaseQuarantineBtn')?.addEventListener('click', releaseQuarantine);
  $('refreshTargetBtn')?.addEventListener('click', () => {
    const rawSide = $('side')?.value.trim() || '';
    const activeTarget = jointState?.target || (UUID.test(rawSide) ? rawSide : '');
    if (activeTarget) fetchTargetStatus(activeTarget);
  });
  $('newSessionBtn')?.addEventListener('click', async () => {
    if (!s || changing) return;
    const mid = s.media_id;
    const meta = selectedMediaMeta;
    if (typeof window.loadMediaSession === 'function') {
      await window.loadMediaSession(mid, meta);
    }
  });

  setupSplitter();
  setupFileSelector();
  setupWorkInfoModal();
  setupApprovalModal();
  setupCommentComposer();

  $('begin').onclick = () => command('start');
  $('stop').onclick = () => command('stop');
  $('side').addEventListener('input', () => {
    commandError = '';
    quarantineError = '';
    invalidateTargetChecks();
    invalidatePreview();
    releaseGate.invalidate();
    releasing = false;
    const rawSide = $('side').value.trim();
    if (approvedTarget && approvedTarget !== rawSide) clearApproval();
    if (targetStatusUuid !== rawSide) {
      targetStatus = null;
      targetStatusUuid = '';
    }
    if (isRustJointAvailable() && isMuseAllowedByServer() && UUID.test(rawSide)) {
      const scheduledToken = targetGate.current();
      const sGen = sessionGen.current();
      targetCheckTimer = setTimeout(() => {
        targetCheckTimer = null;
        if (!targetGate.isCurrent(scheduledToken) || !sessionGen.isCurrent(sGen)) return;
        fetchTargetStatus(rawSide);
      }, 220);
    }
    showJoint();
  });
  $('track').onchange = () => {
    commandError = '';
    invalidatePreview();
    showJoint();
  };
  $('commentaryMode')?.addEventListener('change', () => {
    invalidatePreview();
    showJoint();
  });
  $('commentaryStyle')?.addEventListener('change', () => {
    invalidatePreview();
    showJoint();
  });

  window.showJoint = showJoint;
  window.openFileModal = openFileModal;
  window.closeFileModal = closeFileModal;
  window.openWorkInfoModal = openWorkInfoModal;
  window.closeWorkInfoModal = closeWorkInfoModal;
  window.pollJointNow = pollJointNow;
  window.getCommentStateCounts = () => ({
    items: commentItems.length,
    ids: commentIds.size,
    cards: commentCardsById.size,
    requestIds: commentRequestIds.size,
  });
  setVideoState('empty', null, '動画ファイルを選択してください');
  renderAutoMeta();
  detectCapabilities();
  pollTimer = setInterval(() => {
    if (isMonitor) return;
    if (coreMode === 'unknown' && !capsFetchBusy) detectCapabilities();
    else if (isRustJointAvailable() && s) pollJointNow();
  }, 1000);
  setInterval(showJoint, 500);
})();
