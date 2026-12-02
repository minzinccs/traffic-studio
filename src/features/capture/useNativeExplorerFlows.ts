import { useCallback, useEffect, useRef, useState } from 'react';
import { isTauri } from '@tauri-apps/api/core';
import { bridge, bridgeError } from '../../bridge';
import type { FlowIndexRow } from '../../domain/capture';
import type { StoredEntity } from '../../domain/workspace';
import type { Flow } from '../../domain/types';
import { useNativeWorkspace } from '../storage/useNativeWorkspace';

// The compact index is metadata-only, so a page can be much larger than the old
// 200-entity payload query. The table still renders one page at a time.
const FLOW_LIMIT = 2000;
const SEARCH_DEBOUNCE_MS = 200;
const REVISION_DEBOUNCE_MS = 250;

/** Deterministic negative id so native rows never collide with sample flow ids. */
export function nativeFlowNumericId(entityId: string): number {
  let hash = 0x811c9dc5;
  for (let index = 0; index < entityId.length; index++) {
    hash ^= entityId.charCodeAt(index);
    hash = Math.imul(hash, 0x01000193);
  }
  return -1000000 - (Math.abs(hash) % 1000000000);
}

function formatSizeBytes(value: unknown): string {
  const size = Number(value ?? NaN);
  if (!Number.isFinite(size) || size < 0) return '0 B';
  if (size >= 1048576) return `${(size / 1048576).toFixed(1)} MB`;
  if (size >= 1024) return `${(size / 1024).toFixed(1)} KB`;
  return `${Math.floor(size)} B`;
}

export function mapIndexRowToExplorerFlow(row: FlowIndexRow): Flow {
  const rawUrl = row.url || '';
  let host = 'unknown';
  let path = '/';
  let scheme: 'http' | 'https' = 'https';
  if (rawUrl) {
    try {
      const parsed = new URL(rawUrl);
      host = parsed.host || 'unknown';
      path = `${parsed.pathname}${parsed.search}` || '/';
      scheme = parsed.protocol === 'http:' ? 'http' : 'https';
    } catch {
      host = 'unknown';
      path = rawUrl.slice(0, 256) || '/';
    }
  }
  return {
    id: nativeFlowNumericId(row.id),
    method: row.method || '—',
    host,
    path,
    status: row.status ?? 0,
    type: row.protocol ?? row.kind,
    duration: row.durationMs ?? 0,
    size: formatSizeBytes(row.sizeBytes),
    scheme,
    app: row.app ?? undefined,
  };
}

/** Kept for callers that still hold a full stored flow entity. */
export function mapStoredFlowToExplorerFlow(row: StoredEntity): Flow {
  const payload = (row.payload ?? {}) as Record<string, unknown>;
  const method = typeof payload.method === 'string' && payload.method ? payload.method : '—';
  const rawUrl = typeof payload.url === 'string' ? payload.url : '';
  let host = 'unknown';
  let path = '/';
  let scheme: 'http' | 'https' = 'https';
  if (rawUrl) {
    try {
      const parsed = new URL(rawUrl);
      host = parsed.host || 'unknown';
      path = `${parsed.pathname}${parsed.search}` || '/';
      scheme = parsed.protocol === 'http:' ? 'http' : 'https';
    } catch {
      host = 'unknown';
      path = rawUrl.slice(0, 256) || '/';
    }
  }
  const status = Number(payload.status ?? 0);
  const protocol = typeof payload.protocol === 'string' ? payload.protocol : null;
  const kind = typeof payload.type === 'string' ? payload.type : 'flow';
  return {
    id: nativeFlowNumericId(row.id),
    method,
    host,
    path,
    status: Number.isFinite(status) ? status : 0,
    type: protocol ?? kind,
    duration: Number(payload.durationMs ?? 0) || 0,
    size: formatSizeBytes((payload.responseBody as { size?: unknown } | null)?.size),
    scheme,
    app: typeof payload.app === 'string' && payload.app ? payload.app : undefined,
  };
}

export interface NativeExplorerFlows {
  active: boolean;
  workspaces: { id: string; name: string }[];
  workspaceId: string;
  workspaceName: string;
  setWorkspaceId: (id: string) => void;
  sessions: StoredEntity[];
  sessionId: string;
  setSessionId: (id: string) => void;
  flows: Flow[];
  total: number;
  loading: boolean;
  searching: boolean;
  error: string;
  newName: string;
  setNewName: (value: string) => void;
  creating: boolean;
  createError: string;
  createWorkspace: (name: string) => Promise<void>;
  refresh: () => void;
}

/**
 * Real native explorer data. In the desktop app this reads compact metadata
 * from `flow_index` (search and session filters run in SQLite/FTS) and only
 * loads a full entity when a row is opened. The browser stays idle so sample
 * behavior is unchanged. Native selections use negative synthetic ids and
 * never mix with sample traffic.
 */
export function useNativeExplorerFlows(searchText: string): NativeExplorerFlows {
  const active = isTauri();
  const { workspaces, workspaceId, setWorkspaceId, createWorkspace } = useNativeWorkspace();
  const [flows, setFlows] = useState<Flow[]>([]);
  const [total, setTotal] = useState(0);
  const [sessions, setSessions] = useState<StoredEntity[]>([]);
  const [sessionId, setSessionId] = useState('');
  const [loading, setLoading] = useState(false);
  const [searching, setSearching] = useState(false);
  const [error, setError] = useState('');
  const [newName, setNewName] = useState('');
  const [creating, setCreating] = useState(false);
  const [createError, setCreateError] = useState('');
  const generation = useRef(0);
  const query = searchText.trim();

  const reload = useCallback(async () => {
    if (!active || !workspaceId) return;
    const ticket = ++generation.current;
    const filtered = query.length > 0;
    if (filtered) setSearching(true);
    else setLoading(true);
    try {
      const [page, sessionRows] = await Promise.all([
        bridge.command('flow_index', {
          workspaceId,
          query: filtered ? query.slice(0, 256) : null,
          sessionId: sessionId || null,
          limit: FLOW_LIMIT,
          offset: 0,
          cursor: null,
        }),
        bridge.command('entity_query', { workspaceId, kind: 'session', limit: 200, offset: 0 }),
      ]);
      if (ticket !== generation.current) return;
      setFlows(page.rows.map(mapIndexRowToExplorerFlow));
      setTotal(page.total);
      setSessions(sessionRows);
      setSessionId((current) =>
        current && sessionRows.some((row) => row.id === current) ? current : '',
      );
      setError('');
    } catch (cause) {
      if (ticket === generation.current) {
        setFlows([]);
        setTotal(0);
        setError(bridgeError(cause).message);
      }
    } finally {
      if (ticket === generation.current) {
        setLoading(false);
        setSearching(false);
      }
    }
  }, [active, workspaceId, sessionId, query]);

  useEffect(() => {
    if (!active || !workspaceId) {
      generation.current++;
      setFlows([]);
      setTotal(0);
      setSessions([]);
      setSessionId('');
      setLoading(false);
      setSearching(false);
      setError('');
      return;
    }
    const timer = window.setTimeout(() => void reload(), SEARCH_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [active, workspaceId, sessionId, query, reload]);

  useEffect(() => {
    if (!active || !workspaceId) return;
    let disposed = false;
    let stop: (() => void) | undefined;
    let timer: number | undefined;
    void bridge
      .onRevision((event) => {
        if (event.workspaceId !== workspaceId) return;
        if (event.kind !== 'flow' && event.kind !== 'session') return;
        window.clearTimeout(timer);
        timer = window.setTimeout(() => void reload(), REVISION_DEBOUNCE_MS);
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
  }, [active, workspaceId, reload]);

  useEffect(() => {
    setSessionId('');
  }, [workspaceId]);

  async function create(name: string): Promise<void> {
    setCreating(true);
    setCreateError('');
    try {
      await createWorkspace(name);
      setNewName('');
    } catch (cause) {
      setCreateError(bridgeError(cause).message);
    } finally {
      setCreating(false);
    }
  }

  const workspaceName = workspaces.find((row) => row.id === workspaceId)?.name ?? '';
  return {
    active,
    workspaces,
    workspaceId,
    workspaceName,
    setWorkspaceId,
    sessions,
    sessionId,
    setSessionId,
    flows,
    total,
    loading,
    searching,
    error,
    newName,
    setNewName,
    creating,
    createError,
    createWorkspace: create,
    refresh: () => void reload(),
  };
}
