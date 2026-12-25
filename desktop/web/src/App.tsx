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
  renameToken,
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
      setError("Cannot connect to daemon");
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
  // Inline rename: id of the token being renamed + its draft value.
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [renameValue, setRenameValue] = useState("");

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
    if (secs >= 3600 && secs % 3600 === 0) return `${secs / 3600}h`;
    if (secs >= 60) return `${Math.round(secs / 60)}min`;
    return `${secs}s`;
  };

  const refreshTokens = useCallback(async () => {
    try {
      setTokens(await listTokens());
    } catch {
      // daemon offline — keep last known list
    }
  }, []);

  // Fetch on mount (so the card shows an accurate count) and whenever the
  // modal is opened.
  useEffect(() => {
    refreshTokens();
  }, [tokensOpen, refreshTokens]);

  // Escape closes the modal — except while renaming (Escape only cancels
  // the rename input) or while a freshly issued key is on screen (it is
  // shown once; an accidental Escape must not lose it).
  useEffect(() => {
    if (!tokensOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (renamingId) {
        setRenamingId(null);
        setRenameValue("");
        return;
      }
      if (issuedKey) return;
      setTokensOpen(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [tokensOpen, renamingId, issuedKey]);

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

  const startRename = (t: TokenMeta) => {
    setRenamingId(t.id);
    setRenameValue(t.name);
  };

  const cancelRename = () => {
    setRenamingId(null);
    setRenameValue("");
  };

  const handleRename = async (id: string) => {
    if (tokenBusy) return;
    const name = renameValue.trim();
    if (!name) return;
    setTokenBusy(true);
    try {
      await renameToken(id, name);
      cancelRename();
      await refreshTokens();
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      setTokenBusy(false);
    }
  };

  const fmtDate = (secs: number) =>
    new Date(secs * 1000).toLocaleDateString("en-US", {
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
        <button className="close-btn" onClick={() => hidePopup()} aria-label="Close">
          ✕
        </button>
      </header>

      {error && <div className="error">{error}</div>}

      <section className="card">
        <div className="card-label">Active Model</div>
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
                ? "⏳ Swapping LLM & starting TRELLIS..."
                : "🧊 Open TRELLIS.2 3D (swap + web)"}
            </button>
          ) : (
            <>
              <button
                className="restart-btn"
                style={{ flex: 1 }}
                onClick={() => openUrl(dash.trellis_url || "http://127.0.0.1:7860")}
                disabled={trellisBusy !== null}
              >
                🌐 Open 3D Web
              </button>
              <button
                className="restart-btn"
                style={{ flex: 1 }}
                onClick={handleStopTrellis}
                disabled={trellisBusy !== null}
              >
                {trellisBusy === "stopping" ? "⏳ Restoring LLM..." : "🤖 Back to LLM"}
              </button>
            </>
          )}
        </div>
      </section>

      <section className="card">
        <div className="card-row">
          <span className="card-label">Memory</span>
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
        <div className="card-label">Token Stats</div>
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
            <div className="card-label">Idle Auto-Unload</div>
            <div className="plugin-desc">
              {idle
                ? idle.enable
                  ? `Unloads model after ${fmtIdleTimeout(idle.timeout_secs)} idle · auto-restarts on request`
                  : `Off — when on, unloads model after ${fmtIdleTimeout(idle.timeout_secs)} idle`
                : "--"}
            </div>
          </div>
          <button
            className={`switch ${idle?.enable ? "switch-on" : ""} ${idleBusy ? "switch-busy" : ""}`}
            onClick={handleIdleToggle}
            disabled={idleBusy || !idle}
            aria-label="Idle auto-unload"
          >
            <span className="switch-knob" />
          </button>
        </div>
      </section>

      <section className="card">
        <div className="card-label">Plugins</div>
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

      <section className="card card-clickable" onClick={() => setTokensOpen(true)}>
        <div className="card-row">
          <span className="card-label">API Keys</span>
          <span className="card-hint">
            {tokens.length > 0 ? `${tokens.length} issued` : "None issued"} · Manage ›
          </span>
        </div>
      </section>

      <footer className="footer">
        <button className="restart-btn" onClick={handleRestart}>
          Restart Daemon
        </button>
      </footer>

      {tokensOpen && (
        <div
          className="modal-overlay"
          onClick={() => {
            // A freshly issued key is shown once — an accidental overlay
            // click must not close the modal and lose it.
            if (!issuedKey) setTokensOpen(false);
          }}
        >
          <div className="modal" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <span className="modal-title">API Keys</span>
              <button
                className="close-btn"
                onClick={() => setTokensOpen(false)}
                aria-label="Close"
              >
                ✕
              </button>
            </div>
            <div className="modal-body">
              {error && <div className="error">{error}</div>}
              {issuedKey && (
                <div className="issued-key">
                  <div className="issued-key-label">
                    A new key has been issued. It will not be shown again:
                  </div>
                  <code className="issued-key-value">{issuedKey}</code>
                  <button className="small-btn" onClick={() => setIssuedKey(null)}>
                    OK
                  </button>
                </div>
              )}
              {tokens.length === 0 && !issuedKey && (
                <div className="token-empty">
                  No keys issued. Proxy auth is disabled.
                </div>
              )}
              {tokens.map((t) => (
                <div className="token-row" key={t.id}>
                  <div className="token-info">
                    {renamingId === t.id ? (
                      <div className="token-rename-row">
                        <input
                          className="token-input"
                          autoFocus
                          value={renameValue}
                          onChange={(e) => setRenameValue(e.target.value)}
                          maxLength={128}
                          onKeyDown={(e) => {
                            if (e.key === "Enter") handleRename(t.id);
                            if (e.key === "Escape") {
                              e.stopPropagation();
                              cancelRename();
                            }
                          }}
                        />
                        <button
                          className="small-btn"
                          onClick={() => handleRename(t.id)}
                          disabled={tokenBusy || !renameValue.trim()}
                        >
                          Save
                        </button>
                        <button className="small-btn" onClick={cancelRename} disabled={tokenBusy}>
                          Cancel
                        </button>
                      </div>
                    ) : (
                      <div className="token-name">{t.name}</div>
                    )}
                    <div className="token-meta">
                      {t.key_prefix}… · issued {fmtDate(t.created_at)}
                      {t.last_used_at ? ` · used ${fmtDate(t.last_used_at)}` : " · unused"}
                    </div>
                  </div>
                  {renamingId === t.id ? null : (
                    <>
                      <button
                        className="small-btn"
                        onClick={() => startRename(t)}
                        disabled={tokenBusy}
                        aria-label={`Rename ${t.name}`}
                      >
                        Rename
                      </button>
                      <button
                        className="small-btn danger"
                        onClick={() => handleRevoke(t.id)}
                        disabled={tokenBusy}
                      >
                        Revoke
                      </button>
                    </>
                  )}
                </div>
              ))}
              <div className="token-issue-row">
                <input
                  className="token-input"
                  maxLength={128}
                  placeholder="Key name (e.g. claude-code)"
                  value={newKeyName}
                  onChange={(e) => setNewKeyName(e.target.value)}
                  onKeyDown={(e) => e.key === "Enter" && handleIssue()}
                />
                <button className="small-btn" onClick={handleIssue} disabled={tokenBusy}>
                  Issue
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}