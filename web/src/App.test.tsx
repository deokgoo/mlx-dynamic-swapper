import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import App from './App';

const stats = {
  system_memory: {
    total_gb: 36,
    used_gb: 18,
    used_pct: 50,
    free_pct: 50,
    pressure_status: 'normal',
  },
  daemon: {
    engine: 'Rust Native (Axum)',
    pid: 123,
    ram_mb: 4,
    uptime_secs: 60,
  },
  active_model: 'main',
  main_running: true,
  comfy_running: false,
  trellis_running: false,
  is_locked: false,
};

const fetchMock = vi.fn<typeof fetch>();
let actionResponse: () => Promise<Response>;

beforeEach(() => {
  actionResponse = async () => Response.json({ status: 'locked' });
  fetchMock.mockReset();
  fetchMock.mockImplementation(async (input, init) => {
    if (input === '/v1/system/stats') return Response.json(stats);
    if (input === '/v1/system/models') return Response.json({ models: [], active_main: '' });
    if (init?.method === 'POST') return actionResponse();
    throw new Error(`Unexpected request: ${input}`);
  });
  vi.stubGlobal('fetch', fetchMock);
  vi.stubGlobal(
    'confirm',
    vi.fn(() => true),
  );
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe('dashboard action feedback', () => {
  it('shows a successful lock action', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: /Lock Active Model/ }));

    expect(await screen.findByText('✔ Lock completed')).toBeTruthy();
    expect(fetchMock).toHaveBeenCalledWith('/v1/swap/lock', { method: 'POST' });
  });

  it('shows the JSON error instead of reporting a failed lock as successful', async () => {
    actionResponse = async () => Response.json({ error: 'backend failure' }, { status: 500 });
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: /Lock Active Model/ }));

    expect(await screen.findByText('Swap lock error: backend failure')).toBeTruthy();
    expect(screen.queryByText('✔ Lock completed')).toBeNull();
  });

  it('preserves a plain-text ComfyUI backend error', async () => {
    actionResponse = async () => new Response('Workflow template not found', { status: 400 });
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: /ComfyUI On-Demand Run/ }));

    expect(await screen.findByText(/ComfyUI run error: Workflow template not found/)).toBeTruthy();
    expect(screen.queryByText('✔ ComfyUI workflow finished successfully!')).toBeNull();
  });

  it('clears an earlier success when the next action fails', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: /Lock Active Model/ }));
    await screen.findByText('✔ Lock completed');

    actionResponse = async () => new Response('ComfyUI unavailable', { status: 503 });
    fireEvent.click(screen.getByRole('button', { name: /ComfyUI On-Demand Run/ }));

    expect(await screen.findByText(/ComfyUI run error: ComfyUI unavailable/)).toBeTruthy();
    expect(screen.queryByText('✔ Lock completed')).toBeNull();
  });

  it('clears a success while the next request is pending', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: /Lock Active Model/ }));
    await screen.findByText('✔ Lock completed');

    actionResponse = () => new Promise<Response>(() => {});
    fireEvent.click(screen.getByRole('button', { name: /Lock Active Model/ }));

    expect(screen.queryByText('✔ Lock completed')).toBeNull();
  });

  it('preserves network failure messages without reporting success', async () => {
    actionResponse = async () => {
      throw new Error('Network disconnected');
    };
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: /Lock Active Model/ }));

    expect(await screen.findByText('Swap lock error: Network disconnected')).toBeTruthy();
    expect(screen.queryByText('✔ Lock completed')).toBeNull();
  });
});

describe('dashboard stats honesty', () => {
  it('shows an error instead of fabricated numbers when stats fail', async () => {
    fetchMock.mockImplementation(async (input) => {
      if (input === '/v1/system/stats') return new Response('down', { status: 503 });
      if (input === '/v1/system/models') return Response.json({ models: [], active_main: '' });
      throw new Error(`Unexpected request: ${input}`);
    });
    render(<App />);

    expect(await screen.findByRole('alert')).toBeTruthy();
    expect(screen.getByText(/Daemon stats unavailable \(HTTP 503\)/)).toBeTruthy();
    expect(screen.getByText('Status unknown')).toBeTruthy();
    expect(screen.queryByText(/54762/)).toBeNull();
    expect(screen.queryByText(/54%/)).toBeNull();
    expect(screen.queryByText(/19\.5 GB/)).toBeNull();
    expect(screen.queryByText('Dynamic Swap Ready')).toBeNull();
  });

  it('reports network failure without inventing a daemon', async () => {
    fetchMock.mockImplementation(async (input) => {
      if (input === '/v1/system/stats') throw new Error('Connection refused');
      if (input === '/v1/system/models') return Response.json({ models: [], active_main: '' });
      throw new Error(`Unexpected request: ${input}`);
    });
    render(<App />);

    expect(await screen.findByText(/Daemon stats unavailable \(Connection refused\)/)).toBeTruthy();
    expect(screen.getByText('Daemon offline')).toBeTruthy();
  });
});
