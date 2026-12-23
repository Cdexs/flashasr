import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Strings } from '../i18n';
import { BrandMark } from '../components/BrandMark';

// FLASH-P2b-03：关于页 —— 名称、版本、程序文件夹（配置 / 配对 / 声纹 / 统计 / 日志都在这里）。

interface AppInfo {
  version: string;
  data_dir: string;
}

const AboutPage: React.FC<{ t: Strings }> = ({ t }) => {
  const [info, setInfo] = useState<AppInfo | null>(null);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    invoke<AppInfo>('app_info').then(setInfo).catch(() => {});
  }, []);

  const copyDir = async () => {
    if (!info?.data_dir) return;
    try {
      await navigator.clipboard.writeText(info.data_dir);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch (e) {
      console.error('Copy failed:', e);
    }
  };

  return (
    <div className="page-container">
      <section className="card about-hero">
        <BrandMark size="lg" />
        <h1 className="about-title">{t.about_title}</h1>
        <p className="about-tagline">{t.about_subtitle}</p>
        <span className="pill pill-brand mono" data-testid="about-version">
          {t.about_version} {info?.version ?? t.dash}
        </span>
      </section>

      <section className="card">
        <div className="kv-list">
          <div className="kv-row kv-row-top">
            <span className="kv-label">{t.about_data_dir}</span>
            <div className="kv-value">
              <div className="inline-row inline-nowrap">
                <span className="code-chip">{info?.data_dir ?? t.dash}</span>
                {info?.data_dir && (
                  <button type="button" className="btn btn-secondary btn-sm" onClick={copyDir}>
                    {copied ? t.copied : t.copy}
                  </button>
                )}
                <button
                  type="button"
                  className="btn btn-secondary btn-sm"
                  onClick={() => invoke('open_folder', { kind: 'logs' }).catch(() => {})}
                >
                  {t.open_logs}
                </button>
              </div>
              <span className="hint-text">{t.about_data_hint}</span>
            </div>
          </div>
        </div>
      </section>
    </div>
  );
};

export default AboutPage;
