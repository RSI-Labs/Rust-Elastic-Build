use crate::state::AppState;

pub async fn render(_state: &AppState) -> String {
    r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Elastic Build · Global Build Coordinator</title>
<style>
  :root { color-scheme: dark; --bg:#0d1117; --panel:#161b22; --panel2:#1f2633; --ink:#e6edf3; --muted:#8b949e; --accent:#58a6ff; --green:#3fb950; --amber:#d29922; --red:#f85149; }
  * { box-sizing: border-box; }
  body { margin:0; font:14px/1.5 ui-sans-serif, -apple-system, "Segoe UI", sans-serif; background:var(--bg); color:var(--ink); }
  header { padding:22px 28px; border-bottom:1px solid #30363d; display:flex; align-items:baseline; gap:16px; flex-wrap:wrap; }
  h1 { font-size:20px; margin:0; letter-spacing:.3px; }
  h2 { font-size:15px; margin:0 0 12px; color:var(--accent); text-transform:uppercase; letter-spacing:.08em; }
  .muted { color:var(--muted); }
  main { padding:22px 28px 60px; display:grid; grid-template-columns:repeat(auto-fit,minmax(380px,1fr)); gap:18px; }
  section { background:var(--panel); border:1px solid #30363d; border-radius:10px; padding:18px; min-width:0; }
  .wide { grid-column:1 / -1; }
  .cards { display:grid; grid-template-columns:repeat(auto-fit,minmax(110px,1fr)); gap:10px; }
  .card { background:var(--panel2); border-radius:8px; padding:10px 12px; }
  .card b { display:block; font-size:20px; }
  .card span { color:var(--muted); font-size:12px; }
  table { width:100%; border-collapse:collapse; font-size:13px; }
  th, td { text-align:left; padding:7px 8px; border-bottom:1px solid #30363d; vertical-align:top; }
  th { color:var(--muted); font-weight:600; }
  code, pre { font-family:ui-monospace, SFMono-Regular, Menlo, monospace; font-size:12px; }
  pre { white-space:pre-wrap; max-height:220px; overflow:auto; background:#0b0f14; padding:10px; border-radius:8px; }
  input, select, button { font:inherit; background:#0b0f14; color:var(--ink); border:1px solid #30363d; border-radius:6px; padding:7px 9px; }
  button { background:#21262d; cursor:pointer; }
  button:hover { border-color:var(--accent); }
  button.primary { background:#1f6feb; border-color:#1f6feb; }
  form.inline { display:flex; flex-wrap:wrap; gap:8px; align-items:center; }
  label { color:var(--muted); font-size:12px; display:flex; gap:6px; align-items:center; }
  .alert { border-left:3px solid var(--amber); padding:8px 10px; margin:6px 0; background:#1c1a12; border-radius:4px; }
  .alert.info { border-color:var(--accent); background:#101822; }
  .pill { display:inline-block; padding:1px 7px; border-radius:999px; background:#21262d; font-size:11px; }
  .ok { color:var(--green); } .bad { color:var(--red); }
  .scroll { max-height:300px; overflow:auto; }
</style>
</head>
<body>
<header>
  <h1>Elastic Build</h1>
  <span class="muted">1000 agents · one shared build infrastructure</span>
  <span id="health" class="pill">connecting…</span>
</header>
<main>
  <section class="wide">
    <h2>Status</h2>
    <div class="cards" id="cards"></div>
    <div id="alerts" style="margin-top:12px"></div>
  </section>

  <section>
    <h2>Clients</h2>
    <form class="inline" id="register-form">
      <input name="client_id" placeholder="client id" required>
      <input name="repo_path" placeholder="/absolute/repo/path" required>
      <select name="mode"><option>native</option><option>docker</option><option>remote</option></select>
      <input name="callback_url" placeholder="callback URL (remote)">
      <button class="primary">Register</button>
    </form>
    <div class="scroll" style="margin-top:10px"><table id="clients"><thead><tr><th>Client</th><th>Mode</th><th>Status</th><th>Repo</th></tr></thead><tbody></tbody></table></div>
  </section>

  <section>
    <h2>Dependencies</h2>
    <form class="inline" id="add-dependency-form">
      <input name="client_id" placeholder="client id" required>
      <input name="name" placeholder="package" required>
      <input name="version" placeholder="version" required>
      <input name="optimization" type="number" min="0" max="3" placeholder="opt">
      <select name="profile"><option>release</option><option>debug</option></select>
      <label><input name="pin" type="checkbox"> pin</label>
      <button class="primary">Add</button>
    </form>
    <form class="inline" id="remove-dependency-form" style="margin-top:8px">
      <input name="client_id" placeholder="client id" required>
      <input name="name" placeholder="package" required>
      <input name="version" placeholder="version" required>
      <button>Remove</button>
    </form>
    <pre id="dependency-output" style="margin-top:10px">No operation yet.</pre>
  </section>

  <section>
    <h2>Build Queue</h2>
    <div class="scroll"><table id="actions"><thead><tr><th>Action</th><th>Status</th><th>Profile</th><th>Opt</th><th>Target</th><th>Error</th></tr></thead><tbody></tbody></table></div>
  </section>

  <section>
    <h2>Cached Artifacts</h2>
    <form class="inline" id="pin-form">
      <input name="artifact_id" placeholder="artifact id" required>
      <input name="client_id" placeholder="client id" required>
      <button class="primary">Pin</button>
      <button type="button" id="unpin-button">Unpin</button>
    </form>
    <div class="scroll" style="margin-top:10px"><table id="artifacts"><thead><tr><th>Artifact</th><th>Kind</th><th>Profile</th><th>Opt</th><th>Size</th><th>Download</th></tr></thead><tbody></tbody></table></div>
  </section>

  <section>
    <h2>Garbage Collection</h2>
    <form class="inline" id="gc-form">
      <input name="reason" placeholder="reason" value="dashboard">
      <button class="primary">Run GC</button>
      <button type="button" id="purge-trash">Purge trash</button>
    </form>
    <div class="scroll" style="margin-top:10px"><table id="gc-runs"><thead><tr><th>Reason</th><th>Trashed</th><th>Deleted</th><th>Freed</th><th>When</th></tr></thead><tbody></tbody></table></div>
    <div style="margin-top:10px"><strong>Trash</strong><div id="trash" class="muted">empty</div></div>
  </section>

  <section>
    <h2>Settings</h2>
    <form class="inline" id="settings-form">
      <label>Cache bytes <input name="cache_limit_bytes" type="number" min="0"></label>
      <label>Log bytes <input name="log_limit_bytes" type="number" min="0"></label>
      <label>Default opt <input name="default_optimization" type="number" min="0" max="3"></label>
      <select name="default_build_profile"><option>release</option><option>debug</option></select>
      <label>Max builds <input name="max_concurrent_actions" type="number" min="1"></label>
      <label><input name="pin_enabled" type="checkbox"> pin</label>
      <label><input name="trash_enabled" type="checkbox"> trash</label>
      <select name="download_policy"><option>all</option><option>source_only</option><option>local_platform</option></select>
      <input name="webhook_url" placeholder="webhook URL">
      <button class="primary">Save</button>
    </form>
    <pre id="settings-output" style="margin-top:10px">Loading…</pre>
  </section>

  <section class="wide">
    <h2>Logs</h2>
    <form class="inline" id="log-filter">
      <input name="kind" placeholder="event kind, e.g. action">
      <input name="limit" type="number" value="100" min="1">
      <button>Query</button>
    </form>
    <div class="scroll" style="margin-top:10px"><table id="events"><thead><tr><th>Time</th><th>Kind</th><th>Message</th></tr></thead><tbody></tbody></table></div>
  </section>
</main>
<script>
const $ = (s) => document.querySelector(s);
function esc(value) { return String(value ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c])); }
function fmtBytes(n) { if (!n) return '0 B'; const u=['B','KiB','MiB','GiB','TiB']; let i=0; n=Number(n); while(n>=1024&&i<u.length-1){n/=1024;i++;} return n.toFixed(i?1:0)+' '+u[i]; }
function fmtTime(ms) { return ms ? new Date(Number(ms)).toLocaleString() : '—'; }
async function api(path, options) {
  const response = await fetch(path, options);
  const text = await response.text();
  let body; try { body = text ? JSON.parse(text) : {}; } catch { body = text; }
  if (!response.ok) throw new Error((body && body.error) || response.statusText);
  return body;
}
async function refresh() {
  try {
    const snapshot = await api('/api/v1/monitor');
    const s = snapshot.status;
    $('#health').textContent = 'online · ' + s.uptime_secs + 's';
    $('#health').className = 'pill ok';
    $('#cards').innerHTML = [
      ['Clients online', s.clients_online + '/' + s.clients_total],
      ['Packages', s.packages],
      ['Live artifacts', s.artifacts_live],
      ['Cache', fmtBytes(s.live_bytes) + ' / ' + fmtBytes(s.cache_limit_bytes)],
      ['Queue', s.queue_queued + ' queued · ' + s.queue_running + ' running'],
      ['Trash', fmtBytes(s.trash_bytes)],
      ['Builds passed', s.actions_succeeded],
      ['GC runs', s.gc_runs],
    ].map(([k,v]) => `<div class="card"><b>${esc(v)}</b><span>${esc(k)}</span></div>`).join('');
    $('#alerts').innerHTML = snapshot.alerts.length
      ? snapshot.alerts.map(a => `<div class="alert ${esc(a.level)}"><strong>${esc(a.code)}</strong> — ${esc(a.message)}</div>`).join('')
      : '<span class="muted">No active alerts.</span>';
    const clients = await api('/api/v1/clients');
    $('#clients tbody').innerHTML = clients.clients.map(c => `<tr><td><code>${esc(c.client_id)}</code></td><td>${esc(c.mode)}</td><td class="${c.status==='online'?'ok':'bad'}">${esc(c.status)}</td><td><code>${esc(c.repo_path)}</code></td></tr>`).join('');
    const actions = await api('/api/v1/actions?limit=30');
    $('#actions tbody').innerHTML = actions.actions.map(a => `<tr><td><code>${esc(a.id.slice(0,8))}</code><br><span class="muted">${esc(a.command.slice(0,60))}</span></td><td>${esc(a.status)}</td><td>${esc(a.profile)}</td><td>${esc(a.optimization)}</td><td>${esc(a.target.os)}/${esc(a.target.arch)}</td><td class="bad">${esc(a.error || '')}</td></tr>`).join('');
    const artifacts = await api('/api/v1/artifacts?limit=50');
    $('#artifacts tbody').innerHTML = artifacts.artifacts.map(a => `<tr><td><code>${esc(a.id.slice(0,12))}</code></td><td>${esc(a.kind)}</td><td>${esc(a.profile)}</td><td>${esc(a.optimization)}</td><td>${esc(fmtBytes(a.size_bytes))}</td><td><a href="/api/v1/artifacts/${encodeURIComponent(a.id)}/download">download</a></td></tr>`).join('');
    const runs = await api('/api/v1/gc/runs');
    $('#gc-runs tbody').innerHTML = runs.runs.slice(0,20).map(r => `<tr><td>${esc(r.reason)}</td><td>${esc(r.trashed)}</td><td>${esc(r.deleted)}</td><td>${esc(fmtBytes(r.bytes_freed))}</td><td>${esc(fmtTime(r.finished_at))}</td></tr>`).join('');
    const trash = await api('/api/v1/trash');
    $('#trash').innerHTML = trash.artifacts.length ? trash.artifacts.map(a => `<div><code>${esc(a.id.slice(0,12))}</code> ${esc(a.kind)} · ${esc(fmtBytes(a.size_bytes))}</div>`).join('') : 'empty';
  } catch (err) {
    $('#health').textContent = 'error: ' + err.message;
    $('#health').className = 'pill bad';
  }
}
async function refreshSettings() {
  try {
    const settings = await api('/api/v1/settings');
    const form = $('#settings-form');
    form.cache_limit_bytes.value = settings.cache_limit_bytes;
    form.log_limit_bytes.value = settings.log_limit_bytes;
    form.default_optimization.value = settings.default_optimization;
    form.default_build_profile.value = settings.default_build_profile;
    form.max_concurrent_actions.value = settings.max_concurrent_actions;
    form.pin_enabled.checked = settings.pin_enabled;
    form.trash_enabled.checked = settings.trash_enabled;
    form.download_policy.value = settings.download_policy;
    form.webhook_url.value = settings.webhook_url || '';
    $('#settings-output').textContent = JSON.stringify(settings, null, 2);
  } catch (err) { $('#settings-output').textContent = err.message; }
}
async function refreshLogs() {
  const form = $('#log-filter');
  const params = new URLSearchParams();
  if (form.kind.value) params.set('kind', form.kind.value);
  params.set('limit', form.limit.value || '100');
  try {
    const data = await api('/api/v1/events?' + params.toString());
    $('#events tbody').innerHTML = data.events.map(e => `<tr><td>${esc(fmtTime(e.ts))}</td><td><span class="pill">${esc(e.kind)}</span></td><td>${esc(e.message)}</td></tr>`).join('');
  } catch (err) { $('#events tbody').innerHTML = `<tr><td colspan="3" class="bad">${esc(err.message)}</td></tr>`; }
}
$('#register-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const form = event.target;
  const body = {
    client_id: form.client_id.value,
    repo_path: form.repo_path.value,
    mode: form.mode.value,
    callback_url: form.callback_url.value || null,
  };
  try { await api('/api/v1/clients', {method:'POST', headers:{'content-type':'application/json'}, body:JSON.stringify(body)}); await refresh(); }
  catch (err) { alert(err.message); }
});
$('#add-dependency-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const form = event.target;
  const body = {
    name: form.name.value,
    version: form.version.value,
    optimization: form.optimization.value ? Number(form.optimization.value) : null,
    profile: form.profile.value,
    pin: form.pin.checked,
  };
  try {
    const result = await api(`/api/v1/clients/${encodeURIComponent(form.client_id.value)}/dependencies`, {method:'POST', headers:{'content-type':'application/json'}, body:JSON.stringify(body)});
    $('#dependency-output').textContent = JSON.stringify(result, null, 2);
    await refresh();
  } catch (err) { $('#dependency-output').textContent = err.message; }
});
$('#remove-dependency-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const form = event.target;
  try {
    const result = await api(`/api/v1/clients/${encodeURIComponent(form.client_id.value)}/dependencies/${encodeURIComponent(form.name.value)}/${encodeURIComponent(form.version.value)}`, {method:'DELETE'});
    $('#dependency-output').textContent = JSON.stringify(result, null, 2);
    await refresh();
  } catch (err) { $('#dependency-output').textContent = err.message; }
});
$('#gc-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  try {
    const result = await api('/api/v1/gc', {method:'POST', headers:{'content-type':'application/json'}, body:JSON.stringify({reason:event.target.reason.value})});
    $('#dependency-output').textContent = JSON.stringify(result, null, 2);
    await refresh();
  } catch (err) { alert(err.message); }
});
$('#pin-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const form = event.target;
  try {
    const result = await api(`/api/v1/artifacts/${encodeURIComponent(form.artifact_id.value)}/pin`, {method:'POST', headers:{'content-type':'application/json'}, body:JSON.stringify({client_id: form.client_id.value})});
    $('#dependency-output').textContent = JSON.stringify(result, null, 2);
    await refresh();
  } catch (err) { alert(err.message); }
});
$('#unpin-button').addEventListener('click', async () => {
  const form = $('#pin-form');
  try {
    const result = await api(`/api/v1/artifacts/${encodeURIComponent(form.artifact_id.value)}/pin/${encodeURIComponent(form.client_id.value)}`, {method:'DELETE'});
    $('#dependency-output').textContent = JSON.stringify(result, null, 2);
    await refresh();
  } catch (err) { alert(err.message); }
});
$('#purge-trash').addEventListener('click', async () => {
  try { await api('/api/v1/trash/purge', {method:'POST', headers:{'content-type':'application/json'}, body:'{}'}); await refresh(); }
  catch (err) { alert(err.message); }
});
$('#settings-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const form = event.target;
  const body = {
    cache_limit_bytes: Number(form.cache_limit_bytes.value),
    log_limit_bytes: Number(form.log_limit_bytes.value),
    default_optimization: Number(form.default_optimization.value),
    default_build_profile: form.default_build_profile.value,
    max_concurrent_actions: Number(form.max_concurrent_actions.value),
    pin_enabled: form.pin_enabled.checked,
    trash_enabled: form.trash_enabled.checked,
    download_policy: form.download_policy.value,
    webhook_url: form.webhook_url.value,
  };
  try {
    const result = await api('/api/v1/settings', {method:'PATCH', headers:{'content-type':'application/json'}, body:JSON.stringify(body)});
    $('#settings-output').textContent = JSON.stringify(result, null, 2);
    await refresh();
  } catch (err) { $('#settings-output').textContent = err.message; }
});
$('#log-filter').addEventListener('submit', (event) => { event.preventDefault(); refreshLogs(); });
refresh(); refreshSettings(); refreshLogs();
setInterval(refresh, 5000);
</script>
</body>
</html>"#
        .to_string()
}
