import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getTranslations } from "./i18n";
import { Overview, ServiceState, serviceState } from "./api";
import { BrandMark } from "./components/BrandMark";
import "./styles.css";
import ServicePage from "./pages/Service";
import TerminalsPage from "./pages/Terminals";
import LlmPage from "./pages/Llm";
import AboutPage from "./pages/About";

/** 状态轮询间隔：在线状态靠轮询（控制通道一问一答，开销可忽略）。 */
const POLL_MS = 3000;

function App() {
  const t = getTranslations();
  const [activeTab, setActiveTab] = useState("service");
  const [ov, setOv] = useState<Overview | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);

  useEffect(() => {
    const lang = typeof navigator !== "undefined" ? navigator.language : "zh";
    document.documentElement.lang = lang || "zh";
  }, []);

  const refresh = useCallback(async () => {
    try {
      setOv(await invoke<Overview>("server_overview"));
      setLoadFailed(false);
    } catch (e) {
      console.error("Failed to load overview:", e);
      setLoadFailed(true);
    }
  }, []);

  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, POLL_MS);
    return () => clearInterval(timer);
  }, [refresh]);

  const state: ServiceState = serviceState(ov);
  const stateLabel: Record<ServiceState, string> = {
    stopped: t.st_stopped,
    starting: t.st_starting,
    engine_starting: t.st_engine_starting,
    load_failed: t.st_load_failed,
    loading: t.st_loading,
    paused: t.st_paused,
    running: t.st_running,
  };
  const dotClass: Record<ServiceState, string> = {
    stopped: "stopped",
    starting: "warning",
    engine_starting: "warning",
    load_failed: "error",
    loading: "warning",
    paused: "warning",
    running: "running",
  };

  const renderTab = () => {
    const props = { t, ov, loadFailed, refresh };
    switch (activeTab) {
      case "terminals":
        return <TerminalsPage {...props} />;
      case "llm":
        return <LlmPage t={t} />;
      case "about":
        return <AboutPage t={t} />;
      default:
        return <ServicePage {...props} />;
    }
  };

  const navItems = [
    { id: "service", label: t.nav_service },
    { id: "terminals", label: t.nav_terminals },
    { id: "llm", label: t.nav_llm },
    { id: "about", label: t.nav_about },
  ];

  const navIcons: Record<string, JSX.Element> = {
    service: (
      <svg className="sidebar-nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
        <rect x="3" y="4" width="18" height="6.5" rx="2" />
        <rect x="3" y="13.5" width="18" height="6.5" rx="2" />
        <path d="M7 7.25h.01M7 16.75h.01M11 7.25h6M11 16.75h6" />
      </svg>
    ),
    terminals: (
      <svg className="sidebar-nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
        <rect x="6" y="2.5" width="12" height="19" rx="2.5" />
        <path d="M12 18h.01" />
      </svg>
    ),
    llm: (
      <svg className="sidebar-nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
        <path d="M12 3l1.9 5.1L19 10l-5.1 1.9L12 17l-1.9-5.1L5 10l5.1-1.9L12 3z" />
        <path d="M19 16l.8 2.2L22 19l-2.2.8L19 22l-.8-2.2L16 19l2.2-.8L19 16z" />
      </svg>
    ),
    about: (
      <svg className="sidebar-nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
        <circle cx="12" cy="12" r="9.5" />
        <path d="M12 16v-4M12 8.25h.01" />
      </svg>
    ),
  };

  return (
    <div className="app-shell">
      <aside className="sidebar">
        <div className="brand-lockup">
          <BrandMark size="sm" />
          <div className="brand-meta">
            <span className="brand-name">{t.app_title}</span>
            <span className="brand-sub">{t.brand_tagline_short}</span>
          </div>
        </div>
        <nav aria-label={t.app_title}>
          <ul className="sidebar-nav">
            {navItems.map((item) => {
              const active = activeTab === item.id;
              return (
                <li key={item.id}>
                  <button
                    type="button"
                    className={`sidebar-nav-btn ${active ? "active" : ""}`}
                    aria-current={active ? "page" : undefined}
                    onClick={() => setActiveTab(item.id)}
                  >
                    {navIcons[item.id]}
                    <span>{item.label}</span>
                  </button>
                </li>
              );
            })}
          </ul>
        </nav>
        <button
          type="button"
          className="sidebar-status-btn"
          onClick={() => setActiveTab("service")}
          title={stateLabel[state]}
        >
          <span className={`status-dot ${dotClass[state]}`} aria-hidden="true" />
          <span className="sidebar-status-text">
            <span className="sidebar-status-label">{stateLabel[state]}</span>
            {ov && <span className="sidebar-status-meta">:{ov.port}</span>}
          </span>
        </button>
      </aside>
      <main className="main-content">{renderTab()}</main>
    </div>
  );
}

export default App;
