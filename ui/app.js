const invoke = window.__TAURI__?.core?.invoke;

const els = {
  versionBadge: document.getElementById('versionBadge'),
  navDevicesCount: document.getElementById('navDevicesCount'),
  navUpdateDot: document.getElementById('navUpdateDot'),
  servicePill: document.getElementById('servicePill'),
  servicePillText: document.getElementById('servicePillText'),
  sidebarHostHint: document.getElementById('sidebarHostHint'),
  serverSubtitle: document.getElementById('serverSubtitle'),
  checkUpdateBtn: document.getElementById('checkUpdateBtn'),
  settingsApplyUpdateBtn: document.getElementById('settingsApplyUpdateBtn'),
  settingsUpdateDesc: document.getElementById('settingsUpdateDesc'),
  hideTrayBtn: document.getElementById('hideTrayBtn'),
  updateBanner: document.getElementById('updateBanner'),
  updateBannerText: document.getElementById('updateBannerText'),
  applyUpdateBtn: document.getElementById('applyUpdateBtn'),
  errorBanner: document.getElementById('errorBanner'),
  whipUrlText: document.getElementById('whipUrlText'),
  copyWhipBtn: document.getElementById('copyWhipBtn'),
  mdnsBadge: document.getElementById('mdnsBadge'),
  mdnsSummaryText: document.getElementById('mdnsSummaryText'),
  lanIpList: document.getElementById('lanIpList'),
  autostartToggle: document.getElementById('autostartToggle'),
  closeToTrayToggle: document.getElementById('closeToTrayToggle'),
  openWebBtn: document.getElementById('openWebBtn'),
  quitAppBtn: document.getElementById('quitAppBtn'),
  togglePreviewBtn: document.getElementById('togglePreviewBtn'),
  metricStreamState: document.getElementById('metricStreamState'),
  metricBitrate: document.getElementById('metricBitrate'),
  metricViewers: document.getElementById('metricViewers'),
  previewContainer: document.getElementById('previewContainer'),
  previewVideo: document.getElementById('previewVideo'),
  previewPlaceholder: document.getElementById('previewPlaceholder'),
  packetsCounter: document.getElementById('packetsCounter'),
  viewersList: document.getElementById('viewersList'),
  toast: document.getElementById('toast'),
};

let currentPort = 8080;
let previewEnabled = false;
let previewPc = null;
let toastTimer = null;

// Sidebar Tab Navigation
document.querySelectorAll('.nav-item').forEach((btn) => {
  btn.addEventListener('click', () => {
    const target = btn.dataset.tab;
    document
      .querySelectorAll('.nav-item')
      .forEach((b) => b.classList.toggle('active', b === btn));
    document.querySelectorAll('.tab-pane').forEach((pane) => {
      pane.classList.toggle('active', pane.id === `tab-${target}`);
    });
  });
});

function showToast(msg) {
  els.toast.textContent = msg;
  els.toast.classList.add('visible');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => els.toast.classList.remove('visible'), 2000);
}

function formatDuration(secs) {
  const m = Math.floor(secs / 60).toString().padStart(2, '0');
  const s = (secs % 60).toString().padStart(2, '0');
  return `${m}:${s}`;
}

async function refreshDashboard() {
  if (!invoke) return;
  try {
    const state = await invoke('get_dashboard_state');

    if (state.startup_error) {
      els.errorBanner.textContent = `服务启动异常：${state.startup_error}`;
      els.errorBanner.classList.remove('hidden');
    } else {
      els.errorBanner.classList.add('hidden');
    }

    els.autostartToggle.checked = !!state.autostart_enabled;
    els.closeToTrayToggle.checked = !!state.close_to_tray;

    renderUpdateStatus(state.update_status);

    const info = state.info;
    if (!info) return;

    currentPort = info.port || 8080;
    els.versionBadge.textContent = `v${info.version}`;
    els.serverSubtitle.textContent = `主机 ${info.server_name} · 实时监控推流与本地画面`;
    els.sidebarHostHint.textContent = `端口 ${info.port} · ${
      info.mdns_active ? 'mDNS 广播中' : 'mDNS 未启用'
    }`;
    els.whipUrlText.textContent = `http://127.0.0.1:${info.port}/whip`;

    if (info.stream_active) {
      els.servicePill.classList.add('live');
      els.servicePillText.textContent = 'OBS 推流中';
      els.metricStreamState.textContent = '直播推流中';
      els.metricStreamState.classList.add('live');
    } else {
      els.servicePill.classList.remove('live');
      els.servicePillText.textContent = '待机就绪';
      els.metricStreamState.textContent = '等待推流';
      els.metricStreamState.classList.remove('live');
    }

    const mbps = ((info.video_bitrate_kbps || 0) / 1000).toFixed(2);
    els.metricBitrate.textContent = `${mbps} Mbps`;
    els.metricViewers.textContent = `${info.viewer_count} 台`;
    els.navDevicesCount.textContent = `${info.viewer_count}`;
    els.packetsCounter.textContent = `累计转发 ${(
      info.video_packets || 0
    ).toLocaleString()} 包`;

    els.mdnsBadge.textContent = info.mdns_active
      ? 'mDNS 广播在线'
      : 'mDNS 未启用';
    els.mdnsSummaryText.textContent = info.mdns_active
      ? 'mDNS 自动发现已启用'
      : '请使用局域网 IP 直连';

    if (info.lan_ips && info.lan_ips.length > 0) {
      els.lanIpList.innerHTML = info.lan_ips
        .map((ip) => `<span class="ip-chip">${ip}:${info.port}</span>`)
        .join('');
    } else {
      els.lanIpList.innerHTML = `<span class="ip-chip">127.0.0.1:${info.port}</span>`;
    }

    renderViewers(info.viewers || []);
  } catch (err) {
    console.error('Failed to refresh state:', err);
  }
}

function renderUpdateStatus(st) {
  if (!st) return;
  if (st.state === 'ready') {
    els.navUpdateDot.classList.remove('hidden');
    els.updateBanner.classList.remove('hidden');
    els.updateBannerText.textContent = `新版本 v${st.version} 已在后台静默下载并校验通过！`;
    els.applyUpdateBtn.classList.remove('hidden');
    els.applyUpdateBtn.disabled = false;
    els.applyUpdateBtn.textContent = `立即安装并重启 (v${st.version})`;

    els.settingsApplyUpdateBtn.classList.remove('hidden');
    els.settingsApplyUpdateBtn.disabled = false;
    els.settingsApplyUpdateBtn.textContent = `立即安装 v${st.version}`;
    els.settingsUpdateDesc.textContent = `新版本 v${st.version} 已下载就绪，点击右侧“立即安装”即可自动升级重启`;
  } else if (st.state === 'downloading') {
    els.navUpdateDot.classList.remove('hidden');
    els.updateBanner.classList.remove('hidden');
    const mb = ((st.downloaded_bytes || 0) / (1024 * 1024)).toFixed(1);
    const total = st.total_bytes
      ? ` / ${(st.total_bytes / (1024 * 1024)).toFixed(1)} MB`
      : '';
    const msg = `发现新版本 v${st.version}，后台静默下载中 (${mb}${total})...`;
    els.updateBannerText.textContent = msg;
    els.applyUpdateBtn.classList.add('hidden');
    els.settingsApplyUpdateBtn.classList.add('hidden');
    els.settingsUpdateDesc.textContent = msg;
  } else if (st.state === 'applying') {
    els.updateBanner.classList.remove('hidden');
    els.updateBannerText.textContent = `正在安装 v${st.version} 并自动重启应用...`;
    els.applyUpdateBtn.disabled = true;
    els.settingsApplyUpdateBtn.disabled = true;
  } else if (st.state === 'checking') {
    els.settingsUpdateDesc.textContent = '正在连接 GitHub 检查最新版本清单...';
  } else {
    els.navUpdateDot.classList.add('hidden');
    els.updateBanner.classList.add('hidden');
    els.settingsApplyUpdateBtn.classList.add('hidden');
    els.settingsUpdateDesc.textContent =
      '当前已是最新版本（后台每 30 分钟自动静默检查）';
  }
}

function renderViewers(viewers) {
  if (!viewers.length) {
    els.viewersList.innerHTML = `
      <div class="empty-viewers">
        暂无设备连接<br />
        <span>在同一局域网下打开手机 <strong>OBS 副屏</strong> App 将通过 mDNS 自动发现并毫秒级接入</span>
      </div>`;
    return;
  }
  els.viewersList.innerHTML = viewers
    .map(
      (v) => `
      <div class="viewer-item">
        <div class="viewer-left">
          <span class="viewer-dot"></span>
          <span>${v.remote_ip}<span class="viewer-id">#${v.id}</span></span>
        </div>
        <div class="btn-group">
          <span class="metric-sub">在线 ${formatDuration(v.connected_secs)}</span>
          <button class="btn btn-danger-ghost btn-sm" onclick="kickViewer('${v.full_id}')">断开</button>
        </div>
      </div>`
    )
    .join('');
}

window.kickViewer = async function (fullId) {
  if (!invoke) return;
  await invoke('disconnect_viewer_session', { id: fullId });
  refreshDashboard();
};

async function startLocalPreview() {
  stopLocalPreview();
  previewEnabled = true;
  els.togglePreviewBtn.textContent = '关闭本地预览';
  els.previewPlaceholder.textContent = '正在连接本地 WHEP 实时预览流...';

  try {
    const pc = new RTCPeerConnection();
    previewPc = pc;
    pc.addTransceiver('video', { direction: 'recvonly' });
    pc.ontrack = (ev) => {
      if (ev.streams && ev.streams[0]) {
        els.previewVideo.srcObject = ev.streams[0];
        els.previewContainer.classList.add('active');
      }
    };
    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    const res = await fetch(`http://127.0.0.1:${currentPort}/whep`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/sdp' },
      body: offer.sdp,
    });
    const answerSdp = await res.text();
    await pc.setRemoteDescription({ type: 'answer', sdp: answerSdp });
  } catch (e) {
    els.previewPlaceholder.textContent = '等待 OBS 开始推流...';
  }
}

function stopLocalPreview() {
  previewEnabled = false;
  els.togglePreviewBtn.textContent = '开启本地预览';
  els.previewContainer.classList.remove('active');
  els.previewVideo.srcObject = null;
  els.previewPlaceholder.textContent =
    '本地画面预览当前已关闭 · 点击右上角“开启本地预览”即可实时监看 OBS 画面';
  if (previewPc) {
    try {
      previewPc.close();
    } catch (_) {}
    previewPc = null;
  }
}

async function triggerInstallUpdate() {
  els.applyUpdateBtn.disabled = true;
  els.settingsApplyUpdateBtn.disabled = true;
  els.applyUpdateBtn.textContent = '正在启动更新安装器...';
  try {
    await invoke('install_ready_update');
  } catch (err) {
    showToast(`更新失败: ${err}`);
    els.applyUpdateBtn.disabled = false;
    els.settingsApplyUpdateBtn.disabled = false;
  }
}

// Event Listeners
els.copyWhipBtn.addEventListener('click', async () => {
  try {
    await navigator.clipboard.writeText(els.whipUrlText.textContent);
    showToast('OBS WHIP 推流地址已复制 ✓');
  } catch (_) {}
});

els.autostartToggle.addEventListener('change', async (e) => {
  try {
    const actual = await invoke('set_autostart_enabled', {
      enabled: e.target.checked,
    });
    e.target.checked = actual;
    showToast(actual ? '已开启开机自动启动' : '已关闭开机自动启动');
  } catch (err) {
    e.target.checked = !e.target.checked;
    showToast(`设置失败: ${err}`);
  }
});

els.closeToTrayToggle.addEventListener('change', async (e) => {
  await invoke('set_close_to_tray', { enabled: e.target.checked });
  showToast(
    e.target.checked ? '关闭窗口将隐藏到系统托盘' : '关闭窗口将直接退出服务'
  );
});

els.checkUpdateBtn.addEventListener('click', async () => {
  await invoke('check_for_update');
  showToast('正在后台检查 GitHub 最新版本...');
  setTimeout(refreshDashboard, 1200);
});

els.applyUpdateBtn.addEventListener('click', triggerInstallUpdate);
els.settingsApplyUpdateBtn.addEventListener('click', triggerInstallUpdate);

els.hideTrayBtn.addEventListener('click', () => invoke('hide_window_to_tray'));
els.quitAppBtn.addEventListener('click', () => invoke('quit_application'));
els.openWebBtn.addEventListener('click', () =>
  invoke('open_browser_url', { url: `http://127.0.0.1:${currentPort}/` })
);
els.togglePreviewBtn.addEventListener('click', () => {
  if (previewEnabled) stopLocalPreview();
  else startLocalPreview();
});

refreshDashboard();
setInterval(refreshDashboard, 1000);
