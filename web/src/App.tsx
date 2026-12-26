import React, { useState, useEffect, useCallback } from 'react';
import { throwForApiError } from './api';
import {
  Cpu,
  Layers,
  Image as ImageIcon,
  Lock,
  Unlock,
  RotateCw,
  Terminal,
  Server,
  Zap,
  CheckCircle2,
  AlertTriangle,
  RefreshCw,
  Gauge,
  Copy,
  Check,
  FolderSync,
  Play
} from 'lucide-react';

interface SystemStats {
  system_memory: {
    // 측정 실패 시 데몬이 null로 보고한다 (가짜 기본값 없음).
    total_gb: number | null;
    used_gb: number | null;
    used_pct: number | null;
    free_pct: number | null;
    pressure_status: 'normal' | 'warn' | 'critical' | 'unknown';
  };
  daemon: {
    engine: string;
    pid: number;
    ram_mb: number | null;
    uptime_secs: number;
  };
  active_model: string;
  main_running: boolean;
  comfy_running?: boolean;
  trellis_running?: boolean;
  trellis_url?: string;
  is_locked?: boolean;
  locked_target?: string | null;
}

interface ModelItem {
  id: string;
  path: string;
  role: string;
  is_active: boolean;
  description: string;
}

interface EventLog {
  id: string;
  time: string;
  level: 'info' | 'warn' | 'swap' | 'success';
  message: string;
}

export default function App() {
  const [stats, setStats] = useState<SystemStats | null>(null);
  const [models, setModels] = useState<ModelItem[]>([]);
  const [activeMainModel, setActiveMainModel] = useState<string>('');
  const [loading, setLoading] = useState<boolean>(true);
  const [error, setError] = useState<string | null>(null);
  const [actionLoading, setActionLoading] = useState<string | null>(null);
  const [actionResult, setActionResult] = useState<string | null>(null);
  const [copiedEndpoint, setCopiedEndpoint] = useState<boolean>(false);
  const [logs, setLogs] = useState<EventLog[]>([
    {
      id: 'init-1',
      time: new Date().toLocaleTimeString(),
      level: 'info',
      message: 'Dashboard initialized (Connected to mlx-swapper Rust daemon)',
    },
  ]);

  const addLog = (level: EventLog['level'], message: string) => {
    setLogs((prev) => [
      {
        id: Math.random().toString(36).substring(2, 9),
        time: new Date().toLocaleTimeString(),
        level,
        message,
      },
      ...prev.slice(0, 49),
    ]);
  };

  // 실시간 시스템 상태 및 모델 목록 폴링
  const fetchStats = useCallback(async () => {
    const [statsRes, modelsRes] = await Promise.allSettled([
      fetch('/v1/system/stats'),
      fetch('/v1/system/models'),
    ]);

    if (statsRes.status === 'fulfilled' && statsRes.value.ok) {
      const data: SystemStats = await statsRes.value.json();
      setStats(data);
      setError(null);
    } else {
      // No fabricated fallback: keep the last known stats (if any) and
      // surface the failure instead of inventing memory/daemon numbers.
      const reason =
        statsRes.status === 'rejected'
          ? statsRes.reason instanceof Error
            ? statsRes.reason.message
            : 'Network error'
          : `HTTP ${statsRes.value.status}`;
      setError(`Daemon stats unavailable (${reason})`);
    }

    if (modelsRes.status === 'fulfilled' && modelsRes.value.ok) {
      const mData = await modelsRes.value.json();
      if (mData.models) {
        setModels(mData.models);
        setActiveMainModel(mData.active_main || '');
      }
    }
    setLoading(false);
  }, []);

  useEffect(() => {
    fetchStats();
    const interval = setInterval(fetchStats, 1500);
    return () => clearInterval(interval);
  }, [fetchStats]);

  // 모델 즉시 스왑 요청
  const handleSwitchModel = async (modelId: string) => {
    setActionResult(null);
    setActionLoading(`switch-${modelId}`);
    addLog('swap', `🔄 Model switch requested: ${modelId}`);
    try {
      const res = await fetch('/v1/system/switch-model', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ model: modelId }),
      });
      await throwForApiError(res);
      const data = await res.json();
      addLog('success', `✔ Model swapped successfully to ${data.model}`);
      setActionResult(`Swapped to ${data.model}`);
      fetchStats();
    } catch (err) {
      addLog('warn', `Model switch error: ${err instanceof Error ? err.message : 'Request failed'}`);
    } finally {
      setActionLoading(null);
    }
  };

  // 스왑 락 토글
  const handleToggleLock = async () => {
    const isLocked = stats?.is_locked;
    const targetUrl = isLocked ? '/v1/swap/unlock' : '/v1/swap/lock';
    const actionName = isLocked ? 'Unlock' : 'Lock';
    setActionResult(null);
    setActionLoading(actionName);
    try {
      const res = await fetch(targetUrl, { method: 'POST' });
      await throwForApiError(res);
      const json = await res.json();
      addLog('swap', `Swap Lock state changed: ${JSON.stringify(json)}`);
      setActionResult(`${actionName} completed`);
      fetchStats();
    } catch (err) {
      addLog('warn', `Swap lock error: ${err instanceof Error ? err.message : 'Request failed'}`);
    } finally {
      setActionLoading(null);
    }
  };

  // ComfyUI 단발 테스트
  const handleComfyTest = async () => {
    if (!confirm('Run ComfyUI test workflow? The main LLM will be safely paused to yield Metal VRAM.')) {
      return;
    }
    setActionResult(null);
    setActionLoading('comfy');
    addLog('swap', '🎨 ComfyUI On-demand Swap: Stopping LLM -> Launching ComfyUI');
    try {
      const res = await fetch('/v1/comfy/run', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          action: 't2i',
          prompt: 'A cute futuristic cybernetic robot on an Apple Silicon Mac Studio desk, neon aesthetic',
        }),
      });
      await throwForApiError(res);
      const data = await res.json();
      addLog('success', `✔ ComfyUI run finished! Saved image: ${data.images?.join(', ') || 'Complete'}`);
      setActionResult('ComfyUI workflow finished successfully!');
      fetchStats();
    } catch (err) {
      addLog('warn', `ComfyUI run error: ${err instanceof Error ? err.message : 'Request failed'}`);
    } finally {
      setActionLoading(null);
    }
  };

  // TRELLIS.2 3D Web UI 스왑 기동 (LLM 중지 + 프리로드 + 웹 자동 오픈)
  const handleTrellisStart = async () => {
    setActionResult(null);
    setActionLoading('trellis-start');
    addLog('swap', '🧊 TRELLIS.2 3D Swap: Stopping LLM -> Launching Web UI & preloading 512');
    try {
      const res = await fetch('/v1/trellis/start', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({}),
      });
      await throwForApiError(res);
      const data = await res.json();
      const url = data.url || 'http://127.0.0.1:7860';
      addLog('success', `✔ TRELLIS.2 ready at ${url} (preloading ${data.preload || '512'})`);
      setActionResult(`TRELLIS.2 ready: ${url}`);
      window.open(url, '_blank', 'noopener,noreferrer');
      fetchStats();
    } catch (err) {
      addLog('warn', `TRELLIS.2 start error: ${err instanceof Error ? err.message : 'Request failed'}`);
    } finally {
      setActionLoading(null);
    }
  };

  // TRELLIS.2 종료 및 메인 LLM 복원
  const handleTrellisStop = async () => {
    setActionResult(null);
    setActionLoading('trellis-stop');
    addLog('swap', '🤖 Stopping TRELLIS.2 -> Restoring Main LLM...');
    try {
      const res = await fetch('/v1/trellis/stop', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({}),
      });
      await throwForApiError(res);
      await res.json();
      addLog('success', '✔ Returned to Main LLM (TRELLIS VRAM 100% freed)');
      setActionResult('Restored Main LLM');
      fetchStats();
    } catch (err) {
      addLog('warn', `TRELLIS.2 stop error: ${err instanceof Error ? err.message : 'Request failed'}`);
    } finally {
      setActionLoading(null);
    }
  };

  // 엔드포인트 클립보드 복사
  const copyEndpoint = (url: string) => {
    navigator.clipboard.writeText(url);
    setCopiedEndpoint(true);
    setTimeout(() => setCopiedEndpoint(false), 2000);
  };

  const memPct = stats?.system_memory.used_pct ?? null;
  const memUsedGb = stats?.system_memory.used_gb ?? null;
  const memTotalGb = stats?.system_memory.total_gb ?? null;

  const isMainActive = stats?.active_model === 'main';
  const isComfyActive = stats?.comfy_running || stats?.active_model === 'comfyui';
  const isTrellisActive = stats?.trellis_running || stats?.active_model === 'trellis';
  const trellisUrl = stats?.trellis_url || 'http://127.0.0.1:7860';

  return (
    <div style={{ maxWidth: '1280px', margin: '0 auto', padding: '32px 24px' }}>
      {/* ── Top Header Bar ─────────────────────────────────────────── */}
      <header style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: '28px' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: '16px' }}>
          <div
            style={{
              width: '48px',
              height: '48px',
              borderRadius: '12px',
              background: 'linear-gradient(135deg, #38bdf8 0%, #3b82f6 100%)',
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'center',
              boxShadow: '0 0 20px rgba(56, 189, 248, 0.4)',
            }}
          >
            <Zap size={26} color="#ffffff" />
          </div>
          <div>
            <div style={{ display: 'flex', alignItems: 'center', gap: '10px' }}>
              <h1 style={{ fontSize: '1.5rem', fontWeight: 700, letterSpacing: '-0.02em' }}>
                MLX Dynamic Swapper
              </h1>
              <span className="badge badge-active">Apple Silicon{memTotalGb !== null ? ` (${memTotalGb.toFixed(0)}GB)` : ''}</span>
              <span className="badge badge-online">
                <span className="pulse-dot pulse-green"></span>
                {stats?.daemon.engine || 'Daemon offline'}
              </span>
            </div>
            <p style={{ color: 'var(--text-secondary)', fontSize: '0.875rem', marginTop: '2px' }}>
              Zero-OOM Dynamic Memory Swapper & AI Agent Gateway
            </p>
          </div>
        </div>

        <div style={{ display: 'flex', alignItems: 'center', gap: '12px' }}>
          <button
            className="btn-action"
            onClick={() => fetchStats()}
            title="Refresh now"
          >
            <RefreshCw size={16} />
            Refresh
          </button>
          <div style={{ textAlign: 'right', fontSize: '0.75rem', color: 'var(--text-muted)' }}>
            <div>Daemon PID: <code>{stats?.daemon.pid || '-'}</code></div>
            <div>Daemon RSS: <strong style={{ color: '#34d399' }}>{stats?.daemon.ram_mb ?? '-'} MB</strong></div>
          </div>
        </div>
      </header>

      {error && (
        <div
          role="alert"
          style={{
            padding: '12px 16px',
            marginBottom: '20px',
            borderRadius: '10px',
            background: 'rgba(239, 68, 68, 0.08)',
            border: '1px solid rgba(239, 68, 68, 0.35)',
            color: '#fca5a5',
            fontSize: '0.875rem',
          }}
        >
          {error}
          {stats ? ' — showing last known values.' : ' — no data yet.'}
        </div>
      )}

      {/* ── Quick Connect Banner (OpenAI URL Copy) ────────────────── */}
      <div
        className="glass-panel"
        style={{
          padding: '16px 20px',
          marginBottom: '24px',
          display: 'flex',
          justifyContent: 'space-between',
          alignItems: 'center',
          background: 'rgba(56, 189, 248, 0.05)',
          borderColor: 'rgba(56, 189, 248, 0.2)',
        }}
      >
        <div style={{ display: 'flex', alignItems: 'center', gap: '12px' }}>
          <Server size={20} color="#38bdf8" />
          <div>
            <div style={{ fontSize: '0.9rem', fontWeight: 600, color: '#f8fafc' }}>
              OpenAI-Compatible Local Endpoint
            </div>
            <div style={{ fontSize: '0.8rem', color: 'var(--text-secondary)' }}>
              Use with Cursor, Claude Code, Cline, LibreChat, or Open WebUI
            </div>
          </div>
        </div>

        <div style={{ display: 'flex', alignItems: 'center', gap: '10px' }}>
          <code style={{ background: 'rgba(0,0,0,0.4)', padding: '6px 12px', borderRadius: '6px', fontSize: '0.85rem' }}>
            http://127.0.0.1:1234/v1
          </code>
          <button
            className="btn-action btn-primary"
            style={{ padding: '6px 12px', fontSize: '0.85rem' }}
            onClick={() => copyEndpoint('http://127.0.0.1:1234/v1')}
          >
            {copiedEndpoint ? <Check size={14} color="#34d399" /> : <Copy size={14} />}
            {copiedEndpoint ? 'Copied!' : 'Copy URL'}
          </button>
        </div>
      </div>

      {/* ── Grid Layout: Metrics & System Status ────────────────────── */}
      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(12, 1fr)', gap: '20px', marginBottom: '28px' }}>
        {/* Apple Silicon Unified Memory Gauge (Span 7) */}
        <div className="glass-panel" style={{ gridColumn: 'span 7', padding: '24px' }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'flex-start', marginBottom: '16px' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: '10px' }}>
              <Gauge size={20} color="var(--accent-cyan)" />
              <h2 style={{ fontSize: '1.1rem', fontWeight: 600 }}>Apple Silicon Unified Memory</h2>
            </div>
            <span
              className={`badge ${
                memPct === null
                  ? 'badge-locked'
                  : memPct < 75
                    ? 'badge-online'
                    : memPct < 90
                      ? 'badge-warning'
                      : 'badge-locked'
              }`}
            >
              <span
                className={`pulse-dot ${
                  memPct !== null && memPct < 75 ? 'pulse-green' : 'pulse-amber'
                }`}
              ></span>
              {memPct === null
                ? 'No data'
                : memPct < 75
                  ? 'Optimal (< 75% Green)'
                  : memPct < 90
                    ? 'Warning'
                    : 'Critical (Near Swap)'}
            </span>
          </div>

          <div style={{ display: 'flex', alignItems: 'baseline', gap: '12px', marginBottom: '12px' }}>
            <span style={{ fontSize: '2.5rem', fontWeight: 700, letterSpacing: '-0.03em', color: '#f8fafc' }}>
              {memPct === null ? '—' : `${memPct}%`}
            </span>
            <span style={{ color: 'var(--text-secondary)', fontSize: '1.1rem' }}>
              {memUsedGb === null || memTotalGb === null
                ? '(no data)'
                : `(${memUsedGb.toFixed(1)} GB / ${memTotalGb.toFixed(1)} GB)`}
            </span>
            <span style={{ marginLeft: 'auto', fontSize: '0.85rem', color: '#34d399' }}>
              Zero Disk Swap • Metal VRAM Protected
            </span>
          </div>

          {/* Memory Bar */}
          <div
            style={{
              width: '100%',
              height: '14px',
              borderRadius: '7px',
              background: 'rgba(255, 255, 255, 0.06)',
              overflow: 'hidden',
              position: 'relative',
            }}
          >
            <div
              className="progress-fill"
              style={{
                width: `${memPct ?? 0}%`,
                height: '100%',
                background:
                  memPct === null || memPct < 75
                    ? 'linear-gradient(90deg, #10b981 0%, #38bdf8 100%)'
                    : 'linear-gradient(90deg, #f59e0b 0%, #ef4444 100%)',
                boxShadow: memPct === null || memPct < 75 ? '0 0 12px rgba(56, 189, 248, 0.5)' : '0 0 12px rgba(245, 158, 11, 0.5)',
              }}
            />
          </div>

          <div
            style={{
              display: 'flex',
              justifyContent: 'space-between',
              marginTop: '16px',
              paddingTop: '16px',
              borderTop: '1px solid rgba(255, 255, 255, 0.05)',
              fontSize: '0.8rem',
              color: 'var(--text-secondary)',
            }}
          >
            <div>
              <span style={{ color: 'var(--text-muted)' }}>Swap Policy:</span> Single Occupancy
            </div>
            <div>
              <span style={{ color: 'var(--text-muted)' }}>VRAM Reclamation:</span> 100% POSIX setsid + killpg
            </div>
            <div>
              <span style={{ color: 'var(--text-muted)' }}>Available Headroom:</span>{' '}
              <strong style={{ color: '#f8fafc' }}>{memTotalGb === null || memUsedGb === null ? '—' : `${(memTotalGb - memUsedGb).toFixed(1)} GB`}</strong>
            </div>
          </div>
        </div>

        {/* Swapper Control & Overview (Span 5) */}
        <div className="glass-panel" style={{ gridColumn: 'span 5', padding: '24px' }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: '16px' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: '10px' }}>
              <Server size={20} color="var(--accent-purple)" />
              <h2 style={{ fontSize: '1.1rem', fontWeight: 600 }}>Swap Session Controls</h2>
            </div>
            <span className={`badge ${!stats || stats.is_locked ? 'badge-locked' : 'badge-online'}`}>
              {!stats ? 'Status unknown' : stats.is_locked ? 'Swap Locked' : 'Dynamic Swap Ready'}
            </span>
          </div>

          <p style={{ fontSize: '0.85rem', color: 'var(--text-secondary)', marginBottom: '20px', lineHeight: 1.5 }}>
            Trigger manual swaps or execute on-demand image generation pipelines without triggering system OOMs.
          </p>

          <div style={{ display: 'flex', flexDirection: 'column', gap: '10px' }}>
            <div style={{ display: 'flex', gap: '10px' }}>
              <button
                className={`btn-action ${stats?.is_locked ? 'btn-primary' : ''}`}
                style={{ flex: 1 }}
                onClick={handleToggleLock}
                disabled={actionLoading !== null}
              >
                {stats?.is_locked ? <Unlock size={16} /> : <Lock size={16} />}
                {stats?.is_locked ? 'Unlock Swap' : 'Lock Active Model'}
              </button>

              <button
                className="btn-action btn-primary"
                style={{ flex: 1 }}
                onClick={handleComfyTest}
                disabled={actionLoading !== null}
              >
                <ImageIcon size={16} />
                ComfyUI On-Demand Run
              </button>
            </div>

            {actionLoading && (
              <div style={{ fontSize: '0.8rem', color: '#38bdf8', textAlign: 'center', marginTop: '4px' }}>
                <RotateCw size={14} className="inline animate-spin mr-1" />
                Processing... ({actionLoading})
              </div>
            )}
            {actionResult && !actionLoading && (
              <div style={{ fontSize: '0.8rem', color: '#34d399', textAlign: 'center', marginTop: '4px' }}>
                ✔ {actionResult}
              </div>
            )}
          </div>
        </div>
      </div>

      {/* ── Interactive Model Matrix & Switcher ─────────────────────── */}
      <h2 style={{ fontSize: '1.2rem', fontWeight: 700, marginBottom: '16px', display: 'flex', alignItems: 'center', gap: '8px' }}>
        <Layers size={22} color="var(--accent-cyan)" />
        Active Model Matrix & One-Click Switcher
      </h2>

      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(3, 1fr)', gap: '20px', marginBottom: '28px' }}>
        {/* Layer 1: Main Primary Model */}
        <div
          className={`glass-panel ${isMainActive ? 'glass-panel-glow' : ''}`}
          style={{
            padding: '20px',
            position: 'relative',
            borderColor: isMainActive ? 'rgba(56, 189, 248, 0.4)' : 'var(--border-card)',
          }}
        >
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'flex-start', marginBottom: '12px' }}>
            <span className="badge badge-active">Track 1 • Main LLM</span>
            <span className={`badge ${isMainActive ? 'badge-online' : 'badge-idle'}`}>
              <span className={`pulse-dot ${isMainActive ? 'pulse-green' : 'pulse-gray'}`}></span>
              {isMainActive ? 'ACTIVE (VRAM Claimed)' : 'STANDBY'}
            </span>
          </div>

          <h3 style={{ fontSize: '1.15rem', fontWeight: 700, marginBottom: '4px' }}>
            {activeMainModel || 'DeepSeek-R1-14B / Qwen 27B'}
          </h3>
          <p style={{ fontSize: '0.8rem', color: 'var(--text-secondary)', marginBottom: '16px' }}>
            Primary Reasoning & Coding Engine • Fast Inference
          </p>

          <div style={{ display: 'flex', flexDirection: 'column', gap: '8px', fontSize: '0.8rem', marginBottom: '16px' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>Port Binding:</span>
              <code>1234 (Backend: 18234)</code>
            </div>
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>Thinking Effort:</span>
              <strong style={{ color: '#38bdf8' }}>medium (~1.5s TTFT)</strong>
            </div>
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>Context Length:</span>
              <span>65,536 tokens</span>
            </div>
          </div>

          <button
            className="btn-action"
            style={{ width: '100%', justifyContent: 'center' }}
            onClick={() => handleSwitchModel(activeMainModel)}
            disabled={actionLoading !== null || isMainActive}
          >
            <Play size={14} />
            {isMainActive ? 'Currently Active' : 'Activate Main Model'}
          </button>
        </div>

        {/* Layer 2: ComfyUI Diffusion Pipeline */}
        <div
          className={`glass-panel ${isComfyActive ? 'glass-panel-glow' : ''}`}
          style={{
            padding: '20px',
            position: 'relative',
            borderColor: isComfyActive ? 'rgba(244, 63, 94, 0.4)' : 'var(--border-card)',
          }}
        >
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'flex-start', marginBottom: '12px' }}>
            <span className="badge badge-error">Track 2 • Image Pipeline</span>
            <span className={`badge ${isComfyActive ? 'badge-online' : 'badge-idle'}`}>
              <span className={`pulse-dot ${isComfyActive ? 'pulse-green' : 'pulse-gray'}`}></span>
              {isComfyActive ? 'GENERATING' : 'IDLE (0 MB VRAM)'}
            </span>
          </div>

          <h3 style={{ fontSize: '1.15rem', fontWeight: 700, marginBottom: '4px' }}>
            ComfyUI (Qwen-Image / Flux)
          </h3>
          <p style={{ fontSize: '0.8rem', color: 'var(--text-secondary)', marginBottom: '16px' }}>
            Text-to-Image & Image-to-Image Editing
          </p>

          <div style={{ display: 'flex', flexDirection: 'column', gap: '8px', fontSize: '0.8rem', marginBottom: '16px' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>API Endpoint:</span>
              <code>/v1/comfy/run</code>
            </div>
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>Pipeline VRAM:</span>
              <span>~18-20 GB (Zero Leak)</span>
            </div>
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>Workflow:</span>
              <span>Synchronous HTTP Task</span>
            </div>
          </div>

          <button
            className="btn-action btn-primary"
            style={{ width: '100%', justifyContent: 'center' }}
            onClick={handleComfyTest}
            disabled={actionLoading !== null}
          >
            <ImageIcon size={14} />
            Test Image Run
          </button>
        </div>

        {/* Layer 3: TRELLIS.2 3D Printing Pipeline */}
        <div
          className={`glass-panel ${isTrellisActive ? 'glass-panel-glow' : ''}`}
          style={{
            padding: '20px',
            position: 'relative',
            borderColor: isTrellisActive ? 'rgba(52, 211, 153, 0.5)' : 'var(--border-card)',
          }}
        >
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'flex-start', marginBottom: '12px' }}>
            <span className="badge badge-active">Track 3 • 3D Printing</span>
            <span className={`badge ${isTrellisActive ? 'badge-online' : 'badge-idle'}`}>
              <span className={`pulse-dot ${isTrellisActive ? 'pulse-green' : 'pulse-gray'}`}></span>
              {isTrellisActive ? 'ACTIVE (Web UI Ready)' : 'IDLE (0 MB VRAM)'}
            </span>
          </div>

          <h3 style={{ fontSize: '1.15rem', fontWeight: 700, marginBottom: '4px' }}>
            TRELLIS.2-4B (Metal 3D)
          </h3>
          <p style={{ fontSize: '0.8rem', color: 'var(--text-secondary)', marginBottom: '16px' }}>
            Image-to-3D Solid STL • Auto Preload 512
          </p>

          <div style={{ display: 'flex', flexDirection: 'column', gap: '8px', fontSize: '0.8rem', marginBottom: '16px' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>Web UI:</span>
              <code>{trellisUrl}</code>
            </div>
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>Pipeline VRAM:</span>
              <span>~17-23 GB (Zero Leak)</span>
            </div>
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>Swap Mode:</span>
              <span>Auto-Return on Idle (Busy-Safe)</span>
            </div>
          </div>

          {!isTrellisActive ? (
            <button
              className="btn-action btn-primary"
              style={{ width: '100%', justifyContent: 'center' }}
              onClick={handleTrellisStart}
              disabled={actionLoading !== null}
            >
              <Play size={14} />
              {actionLoading === 'trellis-start' ? 'Swapping & Launching...' : '🧊 Launch TRELLIS.2 (Swap + Web)'}
            </button>
          ) : (
            <div style={{ display: 'flex', gap: '8px' }}>
              <button
                className="btn-action btn-primary"
                style={{ flex: 1, justifyContent: 'center' }}
                onClick={() => window.open(trellisUrl, '_blank', 'noopener,noreferrer')}
                disabled={actionLoading !== null}
              >
                🌐 Open Web
              </button>
              <button
                className="btn-action"
                style={{ flex: 1, justifyContent: 'center' }}
                onClick={handleTrellisStop}
                disabled={actionLoading !== null}
              >
                {actionLoading === 'trellis-stop' ? 'Restoring...' : '🤖 Return LLM'}
              </button>
            </div>
          )}
        </div>
      </div>

      {/* ── Live Event Stream & Logs ─────────────────────────────────── */}
      <div className="glass-panel" style={{ padding: '24px' }}>
        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: '16px' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: '10px' }}>
            <Terminal size={20} color="var(--accent-cyan)" />
            <h2 style={{ fontSize: '1.1rem', fontWeight: 600 }}>Real-Time Swap & Process Logs</h2>
          </div>
          <span style={{ fontSize: '0.8rem', color: 'var(--text-muted)' }}>
            Showing last {logs.length} events
          </span>
        </div>

        <div
          style={{
            background: 'rgba(0, 0, 0, 0.4)',
            borderRadius: '8px',
            padding: '16px',
            maxHeight: '220px',
            overflowY: 'auto',
            fontFamily: 'var(--font-mono)',
            fontSize: '0.8rem',
            lineHeight: 1.6,
          }}
        >
          {logs.map((log) => (
            <div key={log.id} style={{ display: 'flex', gap: '12px', marginBottom: '4px' }}>
              <span style={{ color: 'var(--text-muted)' }}>[{log.time}]</span>
              <span
                style={{
                  color:
                    log.level === 'success'
                      ? '#34d399'
                      : log.level === 'swap'
                      ? '#38bdf8'
                      : log.level === 'warn'
                      ? '#f59e0b'
                      : '#94a3b8',
                  fontWeight: log.level === 'swap' ? 600 : 400,
                }}
              >
                {log.message}
              </span>
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}
