import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Strings, fill, formatFingerprint } from '../i18n';
import { Overview, ServiceState, errKey, serviceState, api } from '../api';

// FLASH-P2b-03：服务页 —— 服务状态（含引擎 / 模型 / 大模型）与接入地址两块卡片。

interface Props {
  t: Strings;
  ov: Overview | null;
  loadFailed: boolean;
  refresh: () => Promise<void>;
}

type CopyTarget = 'url' | 'dir' | 'lan' | 'fp';

const ServicePage: React.FC<Props> = ({ t, ov, loadFailed, refresh }) => {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [wanHost, setWanHost] = useState('');
  const [wanPort, setWanPort] = useState('');
  const [wanDirty, setWanDirty] = useState(false);
  const [wanSaved, setWanSaved] = useState(false);
  const [showDetail, setShowDetail] = useState(false);
  const [copied, setCopied] = useState<CopyTarget | null>(null);
  const [showMissing, setShowMissing] = useState(false);

  const copy = async (text: string, which: CopyTarget) => {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(which);
      setTimeout(() => setCopied(null), 1500);
    } catch (e) {
      console.error('Copy failed:', e);
    }
  };
  const openDownload = () => invoke('open_models_download').catch(() => {});

  useEffect(() => {
    if (ov && !wanDirty) {
      setWanHost(ov.wan_host);
      setWanPort(ov.wan_port ? String(ov.wan_port) : '');
    }
  }, [ov, wanDirty]);

  const run = async (cmd: string, args?: Record<string, unknown>) => {
    setBusy(true);
    setError('');
    try {
      await invoke(cmd, args);
      await refresh();
    } catch (e) {
      setError(t[errKey(e)]);
    } finally {
      setBusy(false);
    }
  };

  const saveWan = async () => {
    const port = parseInt(wanPort, 10);
    await run('server_save_wan', {
      wanHost: wanHost.trim(),
      wanPort: Number.isFinite(port) && port > 0 && port < 65536 ? port : 0,
    });
    setWanDirty(false);
    setWanSaved(true);
    setTimeout(() => setWanSaved(false), 2000);
  };

  const state = serviceState(ov);
  const currentMode = ov?.mode ?? 'realtime';
  const canSwitchMode = state === 'stopped' && !busy;

  const handleSetMode = async (nextMode: 'realtime' | 'flash') => {
    if (nextMode === currentMode || !canSwitchMode) return;
    setBusy(true);
    setError('');
    try {
      await api.setMode(nextMode);
      await refresh();
    } catch (e) {
      setError(t[errKey(e)]);
    } finally {
      setBusy(false);
    }
  };

  const stateLabel: Record<ServiceState, string> = {
    stopped: t.st_stopped,
    starting: t.st_starting,
    engine_starting: t.st_engine_starting,
    load_failed: t.st_load_failed,
    loading: t.st_loading,
    paused: t.st_paused,
    running: t.st_running,
  };
  const pillClass: Record<ServiceState, string> = {
    stopped: 'pill-neutral',
    starting: 'pill-warning',
    engine_starting: 'pill-warning',
    load_failed: 'pill-error',
    loading: 'pill-warning',
    paused: 'pill-warning',
    running: 'pill-success',
  };
  const dotClass: Record<ServiceState, string> = {
    stopped: 'stopped',
    starting: 'warning',
    engine_starting: 'warning',
    load_failed: 'error',
    loading: 'warning',
    paused: 'warning',
    running: 'running',
  };
  const stateHint: Partial<Record<ServiceState, string>> = {
    starting: t.hint_starting,
    loading: t.hint_loading,
    load_failed: t.hint_load_failed,
  };
  const live = state !== 'stopped' && state !== 'starting';
  const missing = ov?.missing_models ?? [];
  const modelsMissing = missing.length > 0;
  const formattedFp = ov?.fingerprint ? formatFingerprint(ov.fingerprint) : '';

  return (
    <div className="page-container">
      <header className="page-header">
        <div className="page-title-group">
          <h1 className="page-title">{t.svc_title}</h1>
        </div>
        {ov && <span className="pill pill-brand mono">:{ov.port}</span>}
      </header>

      {/* ① 服务状态与控制 */}
      <section className="card" data-testid="svc-status-card" aria-label={t.svc_status_section}>
        <div className="card-section">
          {loadFailed && (
            <div className="status-banner error" role="alert" style={{ marginBlockEnd: '0.75rem' }}>
              {t.err_load_failed}
            </div>
          )}
          <div className="hero-bar">
            <div className="hero-status-group">
              <span className={`status-dot ${dotClass[state]}`} aria-hidden="true" />
              <span className="hero-state-title" data-testid="svc-state">
                {stateLabel[state]}
              </span>
              <span className={`pill ${pillClass[state]}`}>
                {currentMode === 'realtime' ? t.svc_mode_realtime : t.svc_mode_flash}
              </span>
            </div>
            <div className="hero-actions">
              {state === 'stopped' ? (
                <button
                  type="button"
                  className="btn btn-primary"
                  data-testid="svc-start"
                  disabled={busy}
                  onClick={() => run('server_set_enabled', { enabled: true })}
                >
                  {t.start}
                </button>
              ) : (
                <>
                  {state === 'paused' ? (
                    <button
                      type="button"
                      className="btn btn-primary"
                      disabled={busy}
                      onClick={() => run('server_set_paused', { paused: false })}
                    >
                      {t.resume}
                    </button>
                  ) : (
                    <button
                      type="button"
                      className="btn btn-secondary"
                      data-testid="svc-pause"
                      disabled={busy || !live}
                      onClick={() => run('server_set_paused', { paused: true })}
                    >
                      {t.pause}
                    </button>
                  )}
                  <button
                    type="button"
                    className="btn btn-danger-soft"
                    data-testid="svc-stop"
                    disabled={busy}
                    onClick={() => run('server_set_enabled', { enabled: false })}
                  >
                    {t.stop}
                  </button>
                </>
              )}
            </div>
          </div>

          {stateHint[state] && !(modelsMissing && state === 'load_failed') && (
            <p className="hint-text" style={{ marginBlockStart: '0.625rem' }}>{stateHint[state]}</p>
          )}
          {live && state === 'paused' && (
            <p className="hint-text hint-warning" style={{ marginBlockStart: '0.625rem' }}>{t.pause_hint}</p>
          )}
          {error && (
            <p className="hint-text hint-error" role="alert" style={{ marginBlockStart: '0.5rem' }}>{error}</p>
          )}
        </div>

        {/* 模式切换与大模型状态 */}
        <div className="card-section" data-testid="svc-mode-row">
          <div className="hero-meta-grid">
            <div className="meta-block">
              <span className="meta-label">{t.svc_mode_label}</span>
              <div className="inline-row">
                <div className="segmented" role="group" aria-label={t.svc_mode_label} data-testid="svc-mode-select">
                  <button
                    type="button"
                    className={`segmented-btn ${currentMode === 'realtime' ? 'active' : ''}`}
                    data-testid="svc-mode-realtime"
                    aria-pressed={currentMode === 'realtime'}
                    disabled={!canSwitchMode}
                    onClick={() => handleSetMode('realtime')}
                  >
                    {t.svc_mode_realtime}
                  </button>
                  <button
                    type="button"
                    className={`segmented-btn ${currentMode === 'flash' ? 'active' : ''}`}
                    data-testid="svc-mode-flash"
                    aria-pressed={currentMode === 'flash'}
                    disabled={!canSwitchMode}
                    onClick={() => handleSetMode('flash')}
                  >
                    {t.svc_mode_flash}
                  </button>
                </div>
                {!canSwitchMode && state !== 'stopped' && (
                  <span className="pill pill-warning" data-testid="svc-mode-locked-hint">
                    {t.mode_locked_hint}
                  </span>
                )}
              </div>
              <span className="hint-text">
                {currentMode === 'realtime' ? t.svc_mode_realtime_desc : t.svc_mode_flash_desc}
              </span>
            </div>

            {live && (
              <div className="meta-block" data-testid="svc-llm">
                <span className="meta-label">{t.llm_status_label}</span>
                <span className={`pill ${ov?.llm_configured ? 'pill-success' : 'pill-neutral'}`}>
                  <span className={`status-dot ${ov?.llm_configured ? 'running' : 'stopped'}`} aria-hidden="true" />
                  {ov?.llm_configured ? t.llm_status_ready : t.llm_status_missing}
                </span>
              </div>
            )}
          </div>
        </div>

        {/* 模型缺失提示（仅缺少时出现） */}
        {modelsMissing && ov && (
          <div className="card-section">
            <div className="callout callout-warning" data-testid="models-missing">
              <div className="callout-title">
                <span aria-hidden="true">⚠</span>
                <span>{t.models_missing_title}</span>
              </div>
              <ol className="steps-list">
                <li className="step-item">
                  <span className="step-num" aria-hidden="true">1</span>
                  <span>{t.models_step_download}</span>
                </li>
                <li className="step-item">
                  <span className="step-num" aria-hidden="true">2</span>
                  <span>{t.models_step_extract}</span>
                </li>
                <li className="step-item">
                  <span className="step-num" aria-hidden="true">3</span>
                  <span>{t.models_step_restart}</span>
                </li>
              </ol>
              <div className="callout-rows">
                <div className="callout-row">
                  <span className="callout-row-label">{t.models_download_label}</span>
                  <div className="inline-row inline-nowrap">
                    <a
                      className="code-chip code-chip-link"
                      href={ov.models_download_url}
                      title={ov.models_download_url}
                      data-testid="models-url"
                      onClick={(e) => { e.preventDefault(); openDownload(); }}
                    >
                      {ov.models_download_url}
                    </a>
                    <button type="button" className="btn btn-primary btn-sm" onClick={openDownload}>
                      {t.models_open_page}
                    </button>
                    <button type="button" className="btn btn-secondary btn-sm" onClick={() => copy(ov.models_download_url, 'url')}>
                      {copied === 'url' ? t.copied : t.copy}
                    </button>
                  </div>
                </div>
                <div className="callout-row">
                  <span className="callout-row-label">{t.models_extract_label}</span>
                  <div className="inline-row inline-nowrap">
                    <span className="code-chip" title={ov.app_dir} data-testid="models-extract-dir">
                      {ov.app_dir}
                    </span>
                    <button type="button" className="btn btn-secondary btn-sm" onClick={() => invoke('open_folder', { kind: 'app' }).catch(() => {})}>
                      {t.open_folder}
                    </button>
                    <button type="button" className="btn btn-secondary btn-sm" onClick={() => copy(ov.app_dir, 'dir')}>
                      {copied === 'dir' ? t.copied : t.copy}
                    </button>
                  </div>
                </div>
              </div>
              <div>
                <button
                  type="button"
                  className="btn btn-link"
                  aria-expanded={showMissing}
                  onClick={() => setShowMissing(!showMissing)}
                >
                  {t.models_missing_detail}
                </button>
                {showMissing && (
                  <p className="hint-text hint-warning" style={{ marginBlockStart: '0.25rem', wordBreak: 'break-all' }}>
                    {fill(t.models_missing_list, { list: missing.join('、') })}
                  </p>
                )}
              </div>
            </div>
          </div>
        )}

        {state === 'load_failed' && ov?.load_error && (
          <div className="card-section">
            <button
              type="button"
              className="btn btn-link"
              aria-expanded={showDetail}
              onClick={() => setShowDetail(!showDetail)}
            >
              {t.load_error_detail}
            </button>
            {showDetail && <pre className="error-pre">{ov.load_error}</pre>}
          </div>
        )}

        {/* 模型目录与快捷入口 */}
        <div className="kv-list" style={{ borderBlockStart: '1px solid var(--border)' }}>
          <div className="kv-row">
            <span className="kv-label">{t.model_dir_label}</span>
            <div className="inline-row inline-nowrap">
              <span className="code-chip" title={ov?.model_dir || ''}>{ov?.model_dir || t.dash}</span>
              <button type="button" className="btn btn-secondary btn-sm" onClick={() => invoke('open_folder', { kind: 'models' }).catch(() => {})}>
                {t.open_models}
              </button>
              <button type="button" className="btn btn-secondary btn-sm" onClick={() => invoke('open_folder', { kind: 'logs' }).catch(() => {})}>
                {t.open_logs}
              </button>
            </div>
          </div>
        </div>
      </section>

      {/* ② 接入地址 */}
      <section className="card" aria-labelledby="svc-network-heading">
        <div className="card-header">
          <h2 id="svc-network-heading" className="card-title">{t.svc_network_section}</h2>
        </div>
        <div className="kv-list">
          <div className="kv-row">
            <span className="kv-label">{t.lan_label}</span>
            <div className="inline-row inline-nowrap">
              <span className="code-chip" data-testid="svc-lan">{ov?.lan || t.lan_unknown}</span>
              {ov?.lan && (
                <button type="button" className="btn btn-secondary btn-sm" onClick={() => copy(ov.lan, 'lan')}>
                  {copied === 'lan' ? t.copied : t.copy}
                </button>
              )}
            </div>
          </div>

          <div className="kv-row kv-row-top">
            <label htmlFor="wan-host-input" className="kv-label">{t.wan_label}</label>
            <div className="kv-value">
              <div className="inline-row inline-nowrap">
                <input
                  id="wan-host-input"
                  className="input"
                  type="text"
                  value={wanHost}
                  placeholder={t.wan_host_placeholder}
                  autoCorrect="off"
                  autoCapitalize="none"
                  spellCheck={false}
                  onChange={(e) => { setWanHost(e.target.value); setWanDirty(true); }}
                />
                <input
                  id="wan-port-input"
                  className="input input-port"
                  type="text"
                  inputMode="numeric"
                  aria-label={t.wan_port_placeholder}
                  value={wanPort}
                  placeholder={ov ? String(ov.port) : t.wan_port_placeholder}
                  onChange={(e) => { setWanPort(e.target.value.replace(/[^0-9]/g, '')); setWanDirty(true); }}
                />
                <button
                  type="button"
                  className={`btn btn-sm ${wanDirty ? 'btn-primary' : 'btn-secondary'}`}
                  disabled={busy || !wanDirty}
                  onClick={saveWan}
                >
                  {wanSaved ? t.saved : t.save}
                </button>
              </div>
              <span className="hint-text">{fill(t.wan_hint, { port: ov?.port ?? '' })}</span>
            </div>
          </div>

          <div className="kv-row kv-row-top">
            <span className="kv-label">{t.fingerprint_label}</span>
            <div className="kv-value">
              <div className="inline-row inline-nowrap">
                <code className="code-chip">{formattedFp || t.dash}</code>
                {ov?.fingerprint && (
                  <button type="button" className="btn btn-secondary btn-sm" onClick={() => copy(ov.fingerprint, 'fp')}>
                    {copied === 'fp' ? t.copied : t.copy}
                  </button>
                )}
              </div>
              <span className="hint-text">{t.fingerprint_hint}</span>
            </div>
          </div>
        </div>
      </section>
    </div>
  );
};

export default ServicePage;
