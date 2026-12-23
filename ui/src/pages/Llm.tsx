import React, { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Strings, TranslationKey } from '../i18n';
import { errKey } from '../api';

// FLASH-P2b-03：输出优化大模型（服务端统一配置）。
// 改动自动保存（停止输入 0.6 秒后写一次，引擎随即热重载）；改地址 / 密钥 / 模型 ⇒ 须重新测试才能启用。

interface LlmConfig {
  api_url: string;
  api_key: string;
  model: string;
  enabled: boolean;
  connectivity_verified: boolean;
}

const SAVE_DELAY_MS = 600;

const testErrKey = (code: unknown): TranslationKey => {
  switch (String(code)) {
    case 'incomplete': return 'llm_err_incomplete';
    case 'unreachable': return 'llm_err_unreachable';
    case 'auth': return 'llm_err_auth';
    case 'bad_request': return 'llm_err_bad_request';
    case 'server': return 'llm_err_server';
    case 'bad_response': return 'llm_err_bad_response';
    default: return 'err_io';
  }
};

const LlmPage: React.FC<{ t: Strings }> = ({ t }) => {
  const [llm, setLlm] = useState<LlmConfig | null>(null);
  const [loadErr, setLoadErr] = useState('');
  const [saveErr, setSaveErr] = useState('');
  const [saved, setSaved] = useState(false);
  const [testing, setTesting] = useState(false);
  const [showKey, setShowKey] = useState(false);
  const [testResult, setTestResult] = useState<{ msg: string; success: boolean } | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    invoke<LlmConfig>('llm_get')
      .then(setLlm)
      .catch((e) => setLoadErr(t[errKey(e)]));
    return () => {
      if (timer.current) clearTimeout(timer.current);
    };
  }, [t]);

  const save = (next: LlmConfig, immediate = false) => {
    setLlm(next);
    if (timer.current) clearTimeout(timer.current);
    const doSave = async () => {
      try {
        await invoke('llm_save', { config: next });
        setSaveErr('');
        setSaved(true);
        setTimeout(() => setSaved(false), 2000);
      } catch (e) {
        setSaveErr(t[errKey(e)]);
      }
    };
    if (immediate) doSave();
    else timer.current = setTimeout(doSave, SAVE_DELAY_MS);
  };

  if (loadErr) {
    return (
      <div className="page-container">
        <header className="page-header">
          <h1 className="page-title">{t.llm_title}</h1>
        </header>
        <div className="status-banner error" role="alert">{loadErr}</div>
      </div>
    );
  }
  if (!llm) return <div className="loading-state">{t.app_loading}</div>;

  const editField = (field: 'api_url' | 'api_key' | 'model', value: string) =>
    save({ ...llm, [field]: value, connectivity_verified: false, enabled: false });

  const canEnable =
    llm.connectivity_verified &&
    llm.api_url.trim().length > 0 &&
    llm.api_key.trim().length > 0 &&
    llm.model.trim().length > 0;

  const handleTest = async () => {
    setTesting(true);
    setTestResult(null);
    try {
      await invoke('llm_test', { config: llm });
      setTestResult({ msg: t.llm_test_success, success: true });
      save({ ...llm, connectivity_verified: true }, true);
    } catch (e) {
      setTestResult({ msg: `${t.llm_test_failed}${t.colon}${t[testErrKey(e)]}`, success: false });
      save({ ...llm, connectivity_verified: false, enabled: false }, true);
    } finally {
      setTesting(false);
    }
  };

  return (
    <div className="page-container">
      <header className="page-header">
        <div className="page-title-group">
          <h1 className="page-title">{t.llm_title}</h1>
          <p className="page-subtitle">{t.llm_intro}</p>
        </div>
      </header>

      <section className="card" aria-labelledby="llm-api-heading">
        {/* 启用开关 + 状态徽章 */}
        <div className="card-section">
          <div className="llm-enable-bar">
            <div className="llm-enable-meta">
              <span className="switch-label">{t.llm_enable}</span>
              <span className={`pill ${llm.connectivity_verified ? 'pill-success' : 'pill-neutral'}`}>
                <span className={`status-dot ${llm.connectivity_verified ? 'running' : 'stopped'}`} aria-hidden="true" />
                {llm.connectivity_verified ? t.llm_test_success : t.llm_status_untested}
              </span>
            </div>
            <label className="switch">
              <input
                type="checkbox"
                role="switch"
                checked={llm.enabled}
                onChange={(e) => {
                  if (e.target.checked && !canEnable) return;
                  save({ ...llm, enabled: e.target.checked }, true);
                }}
                className="switch-input"
                data-testid="llm-enable"
                aria-label={t.llm_enable}
              />
              <span className="switch-track" aria-hidden="true" />
            </label>
          </div>
          {!canEnable && (
            <p className="hint-text" style={{ marginBlockStart: '0.375rem' }}>{t.llm_gate_hint}</p>
          )}
        </div>

        {/* API 表单 */}
        <div className="card-header">
          <h2 id="llm-api-heading" className="card-title">{t.llm_api_config}</h2>
          {saved && <span className="pill pill-success" role="status">{t.llm_saved_hint}</span>}
        </div>
        <div className="kv-list">
          <div className="kv-row">
            <label htmlFor="llm-api-url" className="kv-label">{t.llm_api_url}</label>
            <input
              id="llm-api-url"
              type="url"
              value={llm.api_url}
              onChange={(e) => editField('api_url', e.target.value)}
              className="input mono"
              placeholder="https://api.deepseek.com/v1"
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
            />
          </div>
          <div className="kv-row">
            <label htmlFor="llm-api-key" className="kv-label">{t.llm_api_key}</label>
            <div className="input-secret-wrap">
              <input
                id="llm-api-key"
                type={showKey ? 'text' : 'password'}
                value={llm.api_key}
                onChange={(e) => editField('api_key', e.target.value)}
                className="input mono"
                placeholder="sk-..."
                autoComplete="off"
                autoCorrect="off"
                autoCapitalize="none"
                spellCheck={false}
              />
              <button
                type="button"
                className="input-adorn-btn"
                aria-pressed={showKey}
                aria-label={showKey ? t.hide_secret : t.show_secret}
                onClick={() => setShowKey(!showKey)}
              >
                {showKey ? (
                  <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                    <path d="M17.94 17.94A10.07 10.07 0 0112 20c-7 0-11-8-11-8a18.45 18.45 0 015.06-5.94M9.9 4.24A9.12 9.12 0 0112 4c7 0 11 8 11 8a18.5 18.5 0 01-2.16 3.19m-6.72-1.07a3 3 0 11-4.24-4.24" />
                    <path d="M1 1l22 22" />
                  </svg>
                ) : (
                  <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                    <path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z" />
                    <circle cx="12" cy="12" r="3" />
                  </svg>
                )}
              </button>
            </div>
          </div>
          <div className="kv-row">
            <label htmlFor="llm-model" className="kv-label">{t.llm_model}</label>
            <div className="input-group">
              <input
                id="llm-model"
                type="text"
                value={llm.model}
                onChange={(e) => editField('model', e.target.value)}
                className="input mono"
                placeholder="deepseek-chat"
                autoCorrect="off"
                autoCapitalize="none"
                spellCheck={false}
              />
              <button
                type="button"
                onClick={handleTest}
                disabled={testing}
                className="btn btn-primary"
                data-testid="llm-test"
              >
                {testing ? t.llm_testing : t.llm_test_connection}
              </button>
            </div>
          </div>
        </div>
      </section>

      {testResult && (
        <div className={`status-banner ${testResult.success ? 'success' : 'error'}`} role="status">
          <span aria-hidden="true">{testResult.success ? '✓' : '✕'}</span>
          <span>{testResult.msg}</span>
        </div>
      )}
      {saveErr && <div className="status-banner error" role="alert">{saveErr}</div>}
    </div>
  );
};

export default LlmPage;
