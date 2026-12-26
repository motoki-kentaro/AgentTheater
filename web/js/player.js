'use strict';
const $ = id => document.getElementById(id);
let v = $('video'), s, busy = false;
const ms = t => Number.isFinite(t) ? Math.round(t*1000) : 0;
const fmt = t => [Math.floor(t/3600),Math.floor(t/60)%60,Math.floor(t)%60]
  .map(n=>String(n).padStart(2,'0')).join(':');
function fail(e) {
  $('net').textContent = '接続エラー';
  $('net').dataset.state = 'error';
  $('error').textContent = String(e);
}
async function api(path,data,timeoutMs=4000) {
  const r = await fetch(path,{signal:AbortSignal.timeout(timeoutMs),...(data !== undefined ? {
    method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(data)
  } : {})});
  if (!r.ok) {
    let detail = '';
    let code = null;
    let field = null;
    let apiMessage = '';
    try {
      const body = await r.json();
      if (body && typeof body.error === 'string' && body.error) {
        apiMessage = body.error;
        detail = ': ' + body.error;
      }
      if (body && typeof body.code === 'string') code = body.code;
      if (body && typeof body.field === 'string') field = body.field;
    } catch (_) {}
    const err = Error('HTTP ' + r.status + detail);
    err.status = r.status;
    err.code = code;
    err.field = field;
    err.apiMessage = apiMessage;
    throw err;
  }
  return r.json();
}
async function connect() {
  const mediaSel = $('media');
  if (mediaSel) {
    const list = await api('/api/media');
    mediaSel.replaceChildren(...list.map(id=>new Option(id,id)));
  } else {
    await api('/health');
  }
  $('panel').hidden = false;
  $('net').textContent = '接続済み';
  $('net').dataset.state = 'ok';
}
function notify(event) {
  if (!s) return;
  const ctx = s;
  if (event === 'seeking') ctx.epoch++;
  if (event !== 'heartbeat') ctx.event = event;
  let from = null;
  const t = ms(v.currentTime), played = v.played;
  for (let i=0;i<played.length;i++) {
    if (ms(played.start(i))<=t && t<=ms(played.end(i))) from = ms(played.start(i));
  }
  const packet = {session_id:ctx.session_id,media_id:ctx.media_id,sequence_number:++ctx.seq,
    playback_epoch:ctx.epoch,event_type:event,current_time_ms:t,duration_ms:ms(v.duration),
    playback_rate:v.playbackRate,paused:v.paused,seeking:v.seeking,played_from_ms:from,
    client_monotonic_time_ms:Math.floor(performance.now())};
  const path = '/api/session/'+ctx.session_id+'/playback';
  if (event === 'disconnected') {
    navigator.sendBeacon(path,new Blob([JSON.stringify(packet)],{type:'application/json'}));
    return;
  }
  api(path,packet,2500).then(view=>{
    if (s !== ctx || view.last.sequence_number < ctx.ack) return;
    ctx.ack = view.last.sequence_number;
    ctx.view = view;
    $('net').textContent = '接続済み';
    $('net').dataset.state = 'ok';
    $('error').textContent = v.error ? '動画エラー '+v.error.code : '';
    if (typeof window.onPlaybackAck === 'function') window.onPlaybackAck(view);
    if (view.state==='unknown' && ctx.event==='playing' && !v.paused && !v.seeking && v.readyState>=3)
      notify('playing');
  }).catch(err=>{
    if (s===ctx && packet.sequence_number>ctx.ack) {
      fail(err);
      if (typeof window.onPlaybackError === 'function') window.onPlaybackError(err);
    }
  });
}
async function loadMediaSession(mediaId, meta) {
  if (busy) return false;
  busy = true;
  if (typeof window.onVideoStateChange === 'function') window.onVideoStateChange('loading', meta || null, '');
  try {
    const view = await api('/api/session',{media_id:mediaId});
    notify('disconnected');
    const old = v;
    v = old.cloneNode(false);
    v.controls = false;
    old.replaceWith(v);
    old.pause();
    old.removeAttribute('src');
    old.load();
    s = {...view,seq:0,ack:0,epoch:0,event:'loading',view,meta:meta||null};
    if (typeof window.onSessionCreated === 'function') window.onSessionCreated(s, meta || null);
    const watch = $('watch');
    if (watch) {
      watch.href='/#'+view.session_id;
      watch.hidden=false;
    }
    const ctx = s;
    for (const name of 'loadedmetadata play playing pause seeking seeked waiting stalled ratechange ended error'.split(' '))
      v.addEventListener(name,e=>{
        if (e.target!==v) return;
        if (name==='loadedmetadata' && s===ctx && typeof window.onVideoStateChange==='function') {
          v.controls = true;
          window.onVideoStateChange('ready', ctx.meta, '');
        } else if (name==='error' && s===ctx && typeof window.onVideoStateChange==='function') {
          v.controls = false;
          const code = v.error ? v.error.code : '不明';
          window.onVideoStateChange('error', ctx.meta, 'この動画はブラウザで再生できません（エラーコード ' + code + '）');
        }
        notify(name==='loadedmetadata'?'loaded':name);
      });
    v.src='/media/'+s.media_id;
    return true;
  } catch(err) {
    fail(err);
    if (typeof window.onVideoStateChange === 'function') window.onVideoStateChange('error', meta || null, String(err));
    return false;
  } finally {
    busy=false;
  }
}
window.loadMediaSession = loadMediaSession;
const loadBtn = $('load');
if (loadBtn) {
  loadBtn.onclick = () => {
    const mediaSel = $('media');
    if (mediaSel && mediaSel.value) return loadMediaSession(mediaSel.value);
  };
}
setInterval(()=>notify('heartbeat'),500);
window.addEventListener('pagehide',()=>notify('disconnected'));
setInterval(()=>{
  if (!s) return;
  $('clock').textContent=fmt(v.currentTime)+' / '+fmt(v.duration||0);
  $('status').textContent=s.event+' · '+v.playbackRate+'×';
  $('info').textContent=[
    'Media ID  '+s.media_id+'     Session ID  '+s.session_id,
    'ブラウザ  '+ms(v.currentTime)+' ms     サーバー  '+(s.view.last.current_time_ms??'—')+' ms',
    '状態  '+s.view.state+'     epoch  '+s.epoch+'     通知連番  '+s.seq+' / 受理 '+s.ack,
    '最終受信  '+(s.view.received||'—'),
    '視聴済み候補 (ms)  '+JSON.stringify(s.view.watched)
  ].join('\n');
},200);
if (/^#[a-f0-9]{32}$/.test(location.hash)) {
  $('panel').hidden=false;
  const nav = document.querySelector('nav');
  if (nav) nav.hidden=true;
  const stage = document.querySelector('.stage');
  if (stage) stage.hidden=true;
  const joint = $('joint');
  if (joint) joint.hidden=true;
  const debugPanel = $('debugPanel');
  if (debugPanel) debugPanel.open=true;
  v.hidden=true;
  const monitor = async () => {
    try {
      const view = await api('/api/session/'+location.hash.slice(1));
      $('info').textContent=JSON.stringify(view,null,2);
      $('status').textContent='受信状態 · '+view.state;
      $('net').textContent='監視中';
      $('net').dataset.state='ok';
      $('error').textContent='';
    } catch(err) { fail(err); }
    setTimeout(monitor,1000);
  };
  monitor();
} else {
  connect().catch(fail);
}
