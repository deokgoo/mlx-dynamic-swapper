import { useCallback, useEffect, useState } from "react";
import {
  Dashboard,
  IdleState,
  PLUGIN_DESCS,
  PLUGIN_LABELS,
  PluginStates,
  TokenMeta,
  getDashboard,
  getIdle,
  hidePopup,
  issueToken,
  listTokens,
  openUrl,
  restartSwapper,
  revokeToken,
  setIdle,
  startTrellis,
  stopTrellis,
  togglePlugin,
} from "./api";

function fmt(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

export default function App() {
  const [dash, setDash] = useState<Dashboard | null>(null);
  const [plugins, setPlugins] = useState<PluginStates | null>(null);
  const [toggling, setToggling] = useState<string | null>(null);
  const [trellisBusy, setTrellisBusy] = useState<"starting" | "stopping" | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      const d = await getDashboard();
      setDash(d);
      setPlugins(d.plugins);
      setError(null);
    } catch {
      setError("데몬에 연결할 수 없습니다");
    }
  }, []);

  useEffect(() => {
    refresh();
    const id = setInterval(refresh, 2000);
    return () => clearInterval(id);
  }, [refresh]);

  const handleToggle = async (name: keyof PluginStates) => {
    if (!plugins || toggling) return;
    setToggling(name);
    try {
      const next = await togglePlugin(name, !plugins[name]);
      setPlugins(next);
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      setToggling(null);
    }
  };

  const handleRestart = async () => {
    try {
      await restartSwapper();
      setTimeout(refresh, 1500);
    } catch (e) {
      setError(String(e));
    }
  };

  const handleStartTrellis = async () => {
    if (trellisBusy) return;
    setTrellisBusy("starting");
    setError(null);
    try {
      await startTrellis();
      await refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setTrellisBusy(null);
    }
  };

  const handleStopTrellis = async () => {
    if (trellisBusy) return;
    setTrellisBusy("stopping");
    setError(null);
    try {
      await stopTrellis();
      await refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setTrellisBusy(null);
    }
  };

  // --- API token management ---
  const [tokens, setTokens] = useState<TokenMeta[]>([]);
  const [tokensOpen, setTokensOpen] = useState(false);
  const [newKeyName, setNewKeyName] = useState("");
  const [issuedKey, setIssuedKey] = useState<string | null>(null);
  const [tokenBusy, setTokenBusy] = useState(false);

  // --- Idle auto-unload ---
  const [idle, setIdleState] = useState<IdleState | null>(null);
  const [idleBusy, setIdleBusy] = useState(false);

  const refreshIdle = useCallback(async () => {
    try {
      setIdleState(await getIdle());
    } catch {
      // daemon offline — keep last known state
    }
  }, []);

  useEffect(() => {
    refreshIdle();
    const id = setInterval(refreshIdle, 5000);
    return () => clearInterval(id);
  }, [refreshIdle]);

  const handleIdleToggle = async () => {
    if (!idle || idleBusy) return;
    setIdleBusy(true);
    try {
      setIdleState(await setIdle(!idle.enable));
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      setIdleBusy(false);
    }
  };

  const fmtIdleTimeout = (secs: number) => {
    if (secs >= 3600 && secs % 3600 === 0) return `${secs / 3600}시간`;
    if (secs >= 60) return `${Math.round(secs / 60)}분`;
    return `${secs}초`;
  };

  const refreshTokens = useCallback(async () => {
    try {
      setTokens(await listTokens());
    } catch {
      // daemon offline — keep last known list
    }
  }, []);

  useEffect(() => {
    if (tokensOpen) refreshTokens();
  }, [tokensOpen, refreshTokens]);

  const handleIssue = async () => {
    if (tokenBusy) return;
    setTokenBusy(true);
    try {
      const [, plain] = await issueToken(newKeyName.trim() || "desktop-key");
      setIssuedKey(plain);
      setNewKeyName("");
      await refreshTokens();
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      setTokenBusy(false);
    }
  };

  const handleRevoke = async (id: string) => {
    if (tokenBusy) return;
    setTokenBusy(true);
    try {
      await revokeToken(id);
      await refreshTokens();
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      setTokenBusy(false);
    }
  };

  const fmtDate = (secs: number) =>
    new Date(secs * 1000).toLocaleDateString("ko-KR", {
      month: "short",
      day: "numeric",
    });

  const online = dash?.running ?? false;
  const pressure = dash?.pressure_status ?? "normal";
  const usedPct = dash?.used_pct ?? 0;

  return (
    <div className="popup">
      <header className="header">
        <div className="header-left">
          <span className={`dot ${online ? "dot-on" : "dot-off"}`} />
          <span className="title">mlx-swapper</span>
        </div>
        <button className="close-btn" onClick={() => hidePopup()} aria-label="닫기">
          ✕
        </button>
      </header>

      {error && <div className="error">{error}</div>}

      <section className="card">
        <div className="card-label">활성 모델</div>
        <div className="model-name">{dash?.active_model || "--"}</div>
        <div className="model-meta">
          {dash?.daemon_pid ? (
            <span>
              daemon #{dash.daemon_pid}
              {dash.daemon_ram_mb != null && ` · ${dash.daemon_ram_mb} MB`}
            </span>
          ) : (
            <span>daemon offline</span>
          )}
          {dash?.main_running && <span className="tag">main</span>}
          {dash?.compact_running && <span className="tag">compact</span>}
          {dash?.trellis_running && <span className="tag">trellis-3d</span>}
        </div>
        <div style={{ display: "flex", gap: "8px", marginTop: "10px" }}>
          {!dash?.trellis_running ? (
            <button
              className="restart-btn"
              style={{ flex: 1 }}
              onClick={handleStartTrellis}
              disabled={!online || trellisBusy !== null}
            >
              {trellisBusy === "starting"
                ? "⏳ LLM 스왑 & TRELLIS 기동 중..."
                : "🧊 TRELLIS.2 3D 열기 (스왑+웹)"}
            </button>
          ) : (
            <>
              <button
                className="restart-btn"
                style={{ flex: 1 }}
                onClick={() => openUrl(dash.trellis_url || "http://127.0.0.1:7860")}
                disabled={trellisBusy !== null}
              >
                🌐 3D Web 열기
              </button>
              <button
                className="restart-btn"
                style={{ flex: 1 }}
                onClick={handleStopTrellis}
                disabled={trellisBusy !== null}
              >
                {trellisBusy === "stopping" ? "⏳ LLM 복원 중..." : "🤖 LLM으로 복귀"}
              </button>
            </>
          )}
        </div>
      </section>

      <section className="card">
        <div className="card-row">
          <span className="card-label">메모리</span>
          <span className={`pressure pressure-${pressure}`}>{pressure}</span>
        </div>
        <div className="mem-bar">
          <div
            className={`mem-fill mem-${pressure}`}
            style={{ width: `${Math.min(usedPct, 100)}%` }}
          />
        </div>
        <div className="mem-numbers">
          {dash
            ? `${dash.memory_used_gb.toFixed(1)} / ${dash.memory_total_gb.toFixed(1)} GB (${usedPct}%)`
            : "--"}
        </div>
      </section>

      <section className="card">
        <div className="card-label">토큰 통계</div>
        <div className="stats-grid">
          <div className="stat">
            <div className="stat-value">{fmt(dash?.tokens_in ?? 0)}</div>
            <div className="stat-label">in</div>
          </div>
          <div className="stat">
            <div className="stat-value">{fmt(dash?.tokens_out ?? 0)}</div>
            <div className="stat-label">out</div>
          </div>
          <div className="stat">
            <div className="stat-value">{fmt(dash?.requests ?? 0)}</div>
            <div className="stat-label">requests</div>
          </div>
          <div className="stat">
            <div className="stat-value">{fmt(dash?.swaps ?? 0)}</div>
            <div className="stat-label">swaps</div>
          </div>
        </div>
      </section>

      <section className="card">
        <div className="card-row">
          <div className="plugin-info">
            <div className="card-label">유휴 자동 언로드</div>
            <div className="plugin-desc">
              {idle
                ? idle.enable
                  ? `${fmtIdleTimeout(idle.timeout_secs)} 미사용 시 모델 종료 · 요청 시 자동 재기동`
                  : `꺼짐 — 켜면 ${fmtIdleTimeout(idle.timeout_secs)} 미사용 시 모델 종료`
                : "--"}
            </div>
          </div>
          <button
            className={`switch ${idle?.enable ? "switch-on" : ""} ${idleBusy ? "switch-busy" : ""}`}
            onClick={handleIdleToggle}
            disabled={idleBusy || !idle}
            aria-label="유휴 자동 언로드"
          >
            <span className="switch-knob" />
          </button>
        </div>
      </section>

      <section className="card">
        <div className="card-label">플러그인</div>
        <div className="plugin-list">
          {(Object.keys(PLUGIN_LABELS) as (keyof PluginStates)[]).map((name) => (
            <div className="plugin-row" key={name}>
              <div className="plugin-info">
                <div className="plugin-name">{PLUGIN_LABELS[name]}</div>
                <div className="plugin-desc">{PLUGIN_DESCS[name]}</div>
              </div>
              <button
                className={`switch ${plugins?.[name] ? "switch-on" : ""} ${
                  toggling === name ? "switch-busy" : ""
                }`}
                onClick={() => handleToggle(name)}
                disabled={toggling !== null || !plugins}
                aria-label={PLUGIN_LABELS[name]}
              >
                <span className="switch-knob" />
              </button>
            </div>
          ))}
        </div>
      </section>

      <section className="card">
        <div className="card-row card-clickable" onClick={() => setTokensOpen(!tokensOpen)}>
          <span className="card-label">API 키</span>
          <span className="card-hint">{tokensOpen ? "접기 ▲" : `펼치기 ▼ (${tokens.length}개)`}</span>
        </div>
        {tokensOpen && (
          <div className="token-section">
            {issuedKey && (
              <div className="issued-key">
                <div className="issued-key-label">
                  새 키가 발급되었습니다. 이 키는 다시 표시되지 않습니다:
                </div>
                <code className="issued-key-value">{issuedKey}</code>
                <button className="small-btn" onClick={() => setIssuedKey(null)}>
                  확인
                </button>
              </div>
            )}
            {tokens.length === 0 && !issuedKey && (
              <div className="token-empty">
                발급된 키가 없습니다. 프록시 인증이 비활성 상태입니다.
              </div>
            )}
            {tokens.map((t) => (
              <div className="token-row" key={t.id}>
                <div className="token-info">
                  <div className="token-name">{t.name}</div>
                  <div className="token-meta">
                    {t.key_prefix}… · {fmtDate(t.created_at)} 발급
                    {t.last_used_at ? ` · ${fmtDate(t.last_used_at)} 사용` : " · 미사용"}
                  </div>
                </div>
                <button
                  className="small-btn danger"
                  onClick={() => handleRevoke(t.id)}
                  disabled={tokenBusy}
                >
                  폐기
                </button>
              </div>
            ))}
            <div className="token-issue-row">
              <input
                className="token-input"
                placeholder="키 이름 (예: claude-code)"
                value={newKeyName}
                onChange={(e) => setNewKeyName(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && handleIssue()}
              />
              <button className="small-btn" onClick={handleIssue} disabled={tokenBusy}>
                발급
              </button>
            </div>
          </div>
        )}
      </section>

      <footer className="footer">
        <button className="restart-btn" onClick={handleRestart}>
          Restart Daemon
        </button>
      </footer>
    </div>
  );
}