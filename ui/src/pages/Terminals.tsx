import React, { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Strings, fill, fmtTs, formatFingerprint, formatMinutes } from '../i18n';
import { Overview, TerminalRow, errKey, serviceState } from '../api';

// FLASH-P2b-03：终端页 —— 概况（在线 / 已配对 + 添加）与终端列表（本机置顶；重置声纹、撤销、登录记录）。

interface Props {
  t: Strings;
  ov: Overview | null;
  loadFailed: boolean;
  refresh: () => Promise<void>;
}

interface AddedTerminal {
  terminal_id: string;
  key: string;
  pair_code: string;
  lan: string;
  wan: string;
  uri: string;
  qr_svg: string;
  fingerprint: string;
}

interface SessionRow {
  login_ts: number;
  logout_ts: number | null;
}

type Confirm = { kind: 'revoke' | 'reset_vp'; row: TerminalRow };

const isOutside = (e: React.PointerEvent<HTMLDialogElement>, el: HTMLDialogElement) => {
  const r = el.getBoundingClientRect();
  return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
};

const TerminalsPage: React.FC<Props> = ({ t, ov, refresh }) => {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [added, setAdded] = useState<AddedTerminal | null>(null);
  const [copied, setCopied] = useState(false);
  const [copiedPin, setCopiedPin] = useState(false);
  const [confirm, setConfirm] = useState<Confirm | null>(null);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [sessions, setSessions] = useState<SessionRow[]>([]);
  const addDialogRef = useRef<HTMLDialogElement>(null);
  const confirmDialogRef = useRef<HTMLDialogElement>(null);
  const pressedOutsideRef = useRef(false);

  useEffect(() => {
    const el = addDialogRef.current;
    if (!el || !added) return;
    if (typeof el.showModal === 'function') {
      if (!el.open) el.showModal();
    } else {
      el.setAttribute('open', '');
    }
  }, [added]);

  useEffect(() => {
    const el = confirmDialogRef.current;
    if (!el || !confirm) return;
    if (typeof el.showModal === 'function') {
      if (!el.open) el.showModal();
    } else {
      el.setAttribute('open', '');
    }
  }, [confirm]);

  const running = ov?.running === true;
  const isFlash = ov?.mode === 'flash';
  const canAdd = running && serviceState(ov) !== 'paused';
  const dash = t.dash;
  const nameOf = (row: TerminalRow) => row.device_name || (row.local ? t.local_name : dash);
  const netLabel = (n: string) => (n === 'wan' ? t.net_wan : n === 'lan' ? t.net_lan : dash);

  const run = async (cmd: string, args: Record<string, unknown>, done?: string) => {
    setBusy(true);
    setError('');
    setNotice('');
    try {
      await invoke(cmd, args);
      await refresh();
      if (done) {
        setNotice(done);
        setTimeout(() => setNotice(''), 2500);
      }
    } catch (e) {
      setError(t[errKey(e)]);
    } finally {
      setBusy(false);
    }
  };

  const addTerminal = async () => {
    setBusy(true);
    setError('');
    try {
      setAdded(await invoke<AddedTerminal>('server_add_terminal'));
    } catch (e) {
      setError(t[errKey(e)]);
    } finally {
      setBusy(false);
    }
  };

  const copyUri = async (text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch (e) {
      console.error('Copy failed:', e);
    }
  };

  const copyPin = async (pin: string) => {
    try {
      await navigator.clipboard.writeText(pin);
      setCopiedPin(true);
      setTimeout(() => setCopiedPin(false), 1500);
    } catch (e) {
      console.error('Copy pin failed:', e);
    }
  };

  const toggleDetail = async (row: TerminalRow) => {
    if (expanded === row.id) {
      setExpanded(null);
      return;
    }
    setExpanded(row.id);
    setSessions([]);
    try {
      setSessions(await invoke<SessionRow[]>('server_sessions', { terminalId: row.id }));
    } catch (e) {
      console.error('Failed to load terminal sessions:', e);
    }
  };

  return (
    <div className="page-container">
      <header className="page-header">
        <div className="page-title-group">
          <h1 className="page-title">{t.term_title}</h1>
        </div>
        <div className="page-header-actions">
          <span className="pill pill-neutral" data-testid="term-counts">
            {fill(t.online_paired, { online: ov?.online_count ?? 0, paired: ov?.paired_count ?? 0 })}
          </span>
          <button
            type="button"
            className="btn btn-primary"
            data-testid="term-add"
            disabled={busy || !canAdd}
            onClick={addTerminal}
          >
            {t.add_terminal}
          </button>
        </div>
      </header>

      {!running && <div className="callout">{t.add_need_running}</div>}
      {error && <div className="status-banner error" role="alert">{error}</div>}
      {notice && <div className="status-banner success" role="status">{notice}</div>}

      {/* 终端列表 */}
      <section className="card" data-testid="term-list" aria-labelledby="term-list-heading">
        <div className="card-header">
          <h2 id="term-list-heading" className="card-title">{t.list_section}</h2>
        </div>

        {(!ov || ov.terminals.length === 0) && (
          <div className="empty-panel">{t.list_empty}</div>
        )}

        {ov?.terminals.map((row) => {
          const isOpen = expanded === row.id;
          return (
            <div key={row.id} className="term-row" data-testid={`term-${row.id}`}>
              <div className="term-summary">
                <button
                  type="button"
                  className="term-expand-btn"
                  aria-expanded={isOpen}
                  aria-controls={`term-drawer-${row.id}`}
                  onClick={() => toggleDetail(row)}
                >
                  <div className="term-head">
                    <span className={`status-dot ${row.online ? 'running' : 'stopped'}`} aria-hidden="true" />
                    <span className="term-name">{nameOf(row)}</span>
                    <span className={`pill ${row.online ? 'pill-success' : 'pill-neutral'}`}>
                      {row.online ? t.online : t.offline}
                    </span>
                    {row.local && <span className="pill pill-brand">{t.local_badge}</span>}
                    {!row.local && row.net && <span className="pill pill-neutral">{netLabel(row.net)}</span>}
                    {row.user_id && (
                      <span className="pill pill-neutral mono" data-testid={`term-user-${row.id}`}>
                        {row.user_id}
                      </span>
                    )}
                  </div>

                  <div className="term-meta">
                    {row.local && !row.bound ? (
                      <>
                        <span>{t.local_hint}</span>
                        <span aria-hidden="true">·</span>
                        <span>{t.not_connected_yet}</span>
                      </>
                    ) : (
                      <>
                        {!isFlash && (
                          <span>{t.voiceprint}{t.colon}{row.has_voiceprint ? t.vp_yes : t.vp_no}</span>
                        )}
                        <span>
                          {t.week}{t.duration}{formatMinutes(row.week_speech_ms)}{t.minutes}
                          {t.sep_inner}{t.words}{row.week_words}
                        </span>
                        <span>{t.last_login}{fmtTs(row.last_login_ts, dash)}</span>
                      </>
                    )}
                  </div>
                </button>

                <div className="term-actions">
                  {!isFlash && row.has_voiceprint && (
                    <button
                      type="button"
                      className="btn btn-ghost"
                      disabled={busy}
                      onClick={() => setConfirm({ kind: 'reset_vp', row })}
                    >
                      {t.reset_vp}
                    </button>
                  )}
                  {!row.local && (
                    <button
                      type="button"
                      className="btn btn-ghost btn-ghost-danger"
                      disabled={busy}
                      onClick={() => setConfirm({ kind: 'revoke', row })}
                    >
                      {t.revoke}
                    </button>
                  )}
                  <button
                    type="button"
                    className="btn btn-ghost term-chevron-btn"
                    aria-expanded={isOpen}
                    aria-controls={`term-drawer-${row.id}`}
                    aria-label={t.sessions}
                    onClick={() => toggleDetail(row)}
                  >
                    <svg
                      className={`term-chevron ${isOpen ? 'open' : ''}`}
                      viewBox="0 0 24 24"
                      fill="none"
                      stroke="currentColor"
                      strokeWidth="2"
                      strokeLinecap="round"
                      strokeLinejoin="round"
                      aria-hidden="true"
                    >
                      <path d="M6 9l6 6 6-6" />
                    </svg>
                  </button>
                </div>
              </div>

              {isOpen && (
                <div id={`term-drawer-${row.id}`} className="term-drawer">
                  <div className="inline-row">
                    <span>{t.user_id_label}{t.colon}<code className="mono">{row.user_id || dash}</code></span>
                    <span aria-hidden="true">·</span>
                    <span>{t.device_id_label}{t.colon}<code className="mono">{row.device_id || dash}</code></span>
                    <span aria-hidden="true">·</span>
                    <span>
                      {t.total}{t.duration}{formatMinutes(row.total_speech_ms)}{t.minutes}
                      {t.sep_inner}{t.words}{row.total_words}
                    </span>
                    <span aria-hidden="true">·</span>
                    <span>{t.last_logout}{fmtTs(row.last_logout_ts, dash)}</span>
                  </div>
                  <div className="field-label">{t.sessions}</div>
                  {sessions.length === 0 ? (
                    <div className="hint-text">{t.sessions_empty}</div>
                  ) : (
                    <ul className="session-list">
                      {sessions.map((s, i) => (
                        <li key={i} className="session-item">
                          <span>{fmtTs(s.login_ts, dash)}</span>
                          <span aria-hidden="true">→</span>
                          <span>
                            {s.logout_ts
                              ? `${fmtTs(s.logout_ts, dash)}${t.paren_open}${formatMinutes((s.logout_ts - s.login_ts) * 1000)}${t.minutes}${t.paren_close}`
                              : t.session_open}
                          </span>
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              )}
            </div>
          );
        })}

        <div className="card-footer-note">{t.rules_note}</div>
      </section>

      {/* 添加终端：原生模态对话框（双栏紧凑布局，720p 下免滚动） */}
      {added && (
        <dialog
          ref={addDialogRef}
          className="modal-native modal-add"
          aria-labelledby="term-add-title"
          data-testid="term-add-dialog"
          onCancel={(e) => { e.preventDefault(); setAdded(null); }}
          onClose={() => setAdded(null)}
        >
          <div className="modal-header">
            <h1 id="term-add-title" className="modal-title">{t.add_title}</h1>
            <button type="button" className="modal-close" aria-label={t.close} onClick={() => setAdded(null)}>
              ×
            </button>
          </div>
          <div className="modal-body">
            <div className="pair-top-grid">
              {added.qr_svg && (
                <div className="qr-frame">
                  <div className="qr-svg-wrap" dangerouslySetInnerHTML={{ __html: added.qr_svg }} />
                  <span className="hint-text">{t.add_qr_hint}</span>
                </div>
              )}
              <div className="pair-fields">
                {added.pair_code && (
                  <div className="field-group">
                    <label htmlFor="pair-code-output" className="field-label">{t.pair_code_label}</label>
                    <div className="input-group">
                      <input
                        id="pair-code-output"
                        className="input pin-input"
                        readOnly
                        data-testid="term-add-pair-code"
                        value={added.pair_code}
                        onFocus={(e) => e.target.select()}
                      />
                      <button type="button" className="btn btn-secondary" onClick={() => copyPin(added.pair_code)}>
                        {copiedPin ? t.copied : t.copy}
                      </button>
                    </div>
                  </div>
                )}

                <div className="field-group">
                  <label htmlFor="conn-uri-output" className="field-label">{t.conn_code}</label>
                  <div className="input-group">
                    <input
                      id="conn-uri-output"
                      className="input mono uri-input"
                      readOnly
                      value={added.uri}
                      onFocus={(e) => e.target.select()}
                    />
                    <button type="button" className="btn btn-secondary" onClick={() => copyUri(added.uri)}>
                      {copied ? t.copied : t.copy}
                    </button>
                  </div>
                </div>

                <p className="hint-text hint-warning">{t.add_note}</p>
              </div>
            </div>

            <div className="field-group">
              <span className="field-label">{t.manual}</span>
              <dl className="manual-grid">
                <dt>{t.lan_label}</dt>
                <dd>{added.lan || dash}</dd>
                <dt>{t.wan_label}</dt>
                <dd>{added.wan || dash}</dd>
                <dt>{t.key}</dt>
                <dd><strong>{added.key}</strong></dd>
                <dt>{t.pair_code_label}</dt>
                <dd><strong>{added.pair_code || dash}</strong></dd>
                <dt>{t.fingerprint_label}</dt>
                <dd>{added.fingerprint ? formatFingerprint(added.fingerprint) : dash}</dd>
              </dl>
            </div>
          </div>
          <div className="modal-footer">
            <button type="button" className="btn btn-primary" onClick={() => setAdded(null)}>
              {t.close}
            </button>
          </div>
        </dialog>
      )}

      {/* 撤销 / 重置声纹确认 */}
      {confirm && (
        <dialog
          ref={confirmDialogRef}
          className="modal-native modal-confirm"
          aria-labelledby="term-confirm-title"
          onCancel={(e) => { e.preventDefault(); setConfirm(null); }}
          onClose={() => setConfirm(null)}
          onPointerDown={(e) => { pressedOutsideRef.current = isOutside(e, e.currentTarget); }}
          onPointerUp={(e) => {
            if (pressedOutsideRef.current && isOutside(e, e.currentTarget)) setConfirm(null);
            pressedOutsideRef.current = false;
          }}
        >
          <div className="modal-header">
            <h1 id="term-confirm-title" className="modal-title">
              {confirm.kind === 'revoke' ? t.revoke : t.reset_vp}
            </h1>
            <button type="button" className="modal-close" aria-label={t.close} onClick={() => setConfirm(null)}>
              ×
            </button>
          </div>
          <div className="modal-body">
            <p className="hint-text" style={{ color: 'var(--text-secondary)', fontSize: '0.875rem' }}>
              {fill(confirm.kind === 'revoke' ? t.revoke_confirm : t.reset_vp_confirm, { name: nameOf(confirm.row) })}
            </p>
          </div>
          <div className="modal-footer">
            <button type="button" className="btn btn-secondary" autoFocus onClick={() => setConfirm(null)}>
              {t.cancel}
            </button>
            <button
              type="button"
              className="btn btn-danger"
              data-testid="term-confirm"
              onClick={async () => {
                const { kind, row } = confirm;
                setConfirm(null);
                if (kind === 'revoke') await run('server_revoke', { terminalId: row.id });
                else await run('server_reset_voiceprint', { terminalId: row.id }, t.reset_vp_done);
              }}
            >
              {confirm.kind === 'revoke' ? t.revoke : t.reset_vp}
            </button>
          </div>
        </dialog>
      )}
    </div>
  );
};

export default TerminalsPage;
