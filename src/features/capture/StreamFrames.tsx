import { useCallback, useEffect, useRef, useState } from 'react';
import { bridge, bridgeError } from '../../bridge';
import type { FrameRow } from '../../domain/capture';
import { Button } from '../../shell/Button';
import './streamFrames.css';

const MAX_FRAMES = 500;
const MAX_PREVIEWS = 60;
const PREVIEW_BYTES = 2048;

const opcodeNames: Record<number, string> = {
  1: 'text',
  2: 'binary',
  8: 'close',
  9: 'ping',
  10: 'pong',
};

function decodePreview(base64: string): string {
  try {
    const bytes = Uint8Array.from(atob(base64), (value) => value.charCodeAt(0));
    let control = 0;
    for (const byte of bytes) {
      if (byte === 0 || byte < 9 || (byte > 13 && byte < 32)) control++;
    }
    if (bytes.length > 0 && control / bytes.length > 0.1) {
      const head = Array.from(bytes.slice(0, 96), (byte) => byte.toString(16).padStart(2, '0')).join(' ');
      return `[binary payload] ${head}${bytes.length > 96 ? ' …' : ''}`;
    }
    return new TextDecoder().decode(bytes);
  } catch {
    return '[payload could not be decoded]';
  }
}

function directionLabel(direction: string, stream: string): string {
  if (stream === 'sse') return 'server → client';
  if (direction === 'request') return 'client → server';
  if (direction === 'response') return 'server → client';
  return direction;
}

function frameLabel(frame: FrameRow): string {
  if (frame.stream === 'sse') return frame.event?.trim() || 'message';
  const name = opcodeNames[frame.opcode] ?? `opcode ${frame.opcode}`;
  return `${name} · #${frame.opcode}`;
}

function timeLabel(timestamp: number | null): string {
  return typeof timestamp === 'number' && Number.isFinite(timestamp)
    ? new Date(timestamp).toLocaleTimeString()
    : '—';
}

/**
 * Real WebSocket/SSE frames for one native flow. Frames live in SQLite as
 * `type:"frame"` entities; payloads are body references read on demand and
 * never mixed with the browser preview fixtures.
 */
export function StreamFrames({ workspaceId, flowId, stream, active = true }: {
  workspaceId: string;
  flowId: string;
  stream: 'websocket' | 'sse';
  active?: boolean;
}) {
  const [frames, setFrames] = useState<FrameRow[]>([]);
  const [total, setTotal] = useState(0);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');
  const [previews, setPreviews] = useState<Record<string, string>>({});
  const generation = useRef(0);

  const load = useCallback(async () => {
    if (!active || !workspaceId || !flowId) return;
    const ticket = ++generation.current;
    setLoading(true);
    try {
      const page = await bridge.command('flow_frames', { workspaceId, flowId, limit: MAX_FRAMES, offset: 0 });
      if (ticket !== generation.current) return;
      setFrames(page.frames);
      setTotal(page.total);
      setError('');
      const pending = page.frames.filter((frame) => frame.body?.id).slice(0, MAX_PREVIEWS);
      const entries = await Promise.all(pending.map(async (frame) => {
        try {
          const chunk = await bridge.command('body_read', {
            workspaceId,
            id: frame.body!.id,
            offset: 0,
            length: PREVIEW_BYTES,
          });
          const text = decodePreview(chunk.data);
          return [frame.id, chunk.eof ? text : `${text}\n[Preview truncated]`] as const;
        } catch {
          return [frame.id, '[payload unavailable]'] as const;
        }
      }));
      if (ticket !== generation.current) return;
      setPreviews(Object.fromEntries(entries));
    } catch (cause) {
      if (ticket !== generation.current) return;
      setFrames([]);
      setTotal(0);
      setPreviews({});
      setError(bridgeError(cause).message);
    } finally {
      if (ticket === generation.current) setLoading(false);
    }
  }, [active, workspaceId, flowId]);

  useEffect(() => {
    generation.current++;
    setFrames([]);
    setTotal(0);
    setPreviews({});
    setError('');
  }, [workspaceId, flowId, stream]);

  useEffect(() => {
    void load();
    return () => { generation.current++; };
  }, [load]);

  useEffect(() => {
    if (!active) return;
    let disposed = false;
    let stop: (() => void) | undefined;
    let timer: number | undefined;
    void bridge
      .onRevision((event) => {
        if (event.workspaceId !== workspaceId || event.kind !== 'flow') return;
        window.clearTimeout(timer);
        timer = window.setTimeout(() => void load(), 400);
      })
      .then((fn) => {
        if (disposed) fn();
        else stop = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      stop?.();
      window.clearTimeout(timer);
    };
  }, [active, workspaceId, load]);

  const label = stream === 'sse' ? 'SSE events' : 'WebSocket frames';
  const empty = !loading && !error && frames.length === 0;

  return (
    <div className="stream-frames" aria-busy={loading}>
      <div className="stream-frames-toolbar">
        <span role="status">
          {error || (loading ? `Reading ${label}…` : `${frames.length} of ${total} ${label}`)}
        </span>
        <Button size="sm" disabled={loading} onClick={() => void load()}>Refresh</Button>
      </div>
      {empty && (
        <p className="no-results">
          No {label} recorded for this flow. {stream === 'websocket'
            ? 'Only HTTP/1.1 upgrades are captured; HTTP/2 extended CONNECT stays an opaque 501 flow.'
            : 'SSE capture starts when the origin answers with text/event-stream.'}
        </p>
      )}
      {frames.length > 0 && (
        <ol className="stream-frame-list">
          {frames.map((frame) => (
            <li className="stream-frame" key={frame.id} data-direction={frame.direction}>
              <div className="stream-frame-head">
                <span className={`stream-frame-direction ${frame.direction}`}>{directionLabel(frame.direction, stream)}</span>
                <span className="stream-frame-kind">{frameLabel(frame)}</span>
                <time className="stream-frame-time">{timeLabel(frame.timestamp)}</time>
                {stream === 'sse' && frame.lastEventId && <span className="stream-frame-meta">id: {frame.lastEventId}</span>}
                {frame.body && <span className="stream-frame-meta">{frame.body.size} B</span>}
              </div>
              <pre className="stream-frame-body">
                {previews[frame.id] ?? (frame.body ? 'Loading payload…' : 'No payload')}
              </pre>
            </li>
          ))}
        </ol>
      )}
      {total > frames.length && (
        <p className="stream-frames-more">Showing the first {frames.length} of {total} {label}.</p>
      )}
    </div>
  );
}
