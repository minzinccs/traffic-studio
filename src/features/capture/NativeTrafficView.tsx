import { useCallback, useEffect, useRef, useState } from 'react';
import { bridge, bridgeError } from '../../bridge';
import type { StoredEntity, BodyReference } from '../../domain/workspace';
import type { CaptureStatus, FlowIndexRow } from '../../domain/capture';
import { SearchField } from '../../shell/SearchField';
import { SelectField } from '../../shell/SelectField';
import { Button } from '../../shell/Button';
import { stageDecoderInput } from '../tools/decoderInbox';
import { StreamFrames } from './StreamFrames';
import './nativeTrafficView.css';

type Props = {
  direction?: 'horizontal' | 'vertical';
  onConfigure: () => void;
  onNewRequest: () => void;
  onOpenFile: () => void;
};

// One index page is metadata-only; 500 rows stay cheap to render and to scroll.
const FLOW_PAGE = 500;

export function NativeTrafficView({ direction = 'horizontal', onConfigure, onNewRequest, onOpenFile }: Props) {
  const [workspaceId, setWorkspaceId] = useState('');
  const [workspaceName, setWorkspaceName] = useState('');
  const [status, setStatus] = useState<CaptureStatus | null>(null);
  const [sessions, setSessions] = useState<StoredEntity[]>([]);
  const [session, setSession] = useState('');
  const [rows, setRows] = useState<FlowIndexRow[]>([]);
  const [total, setTotal] = useState(0);
  const [cursor, setCursor] = useState<string | null>(null);
  const [cursorStack, setCursorStack] = useState<Array<string | null>>([]);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [query, setQuery] = useState('');
  const [loading, setLoading] = useState(false);
  const [bodyLoading, setBodyLoading] = useState(false);
  const [message, setMessage] = useState('');
  const [selectedRow, setSelectedRow] = useState<FlowIndexRow | null>(null);
  const [selected, setSelected] = useState<StoredEntity | null>(null);
  const [body, setBody] = useState('');
  const [inspectorTab, setInspectorTab] = useState<'detail' | 'frames' | 'events'>('detail');
  const generation = useRef(0);
  const bodyGeneration = useRef(0);

  const reload = useCallback(async () => {
    const ticket = ++generation.current;
    setLoading(true);
    try {
      const [workspaceRows, state, list, page] = await Promise.all([
        bridge.command('workspace_list', undefined),
        bridge.command('capture_status', undefined),
        workspaceId ? bridge.command('entity_query', { workspaceId, kind: 'session', limit: 200, offset: 0 }) : Promise.resolve([] as StoredEntity[]),
        workspaceId
          ? bridge.command('flow_index', {
              workspaceId,
              query: query.trim() ? query.trim().slice(0, 256) : null,
              sessionId: session || null,
              limit: FLOW_PAGE,
              offset: 0,
              cursor,
            })
          : Promise.resolve({ rows: [] as FlowIndexRow[], total: 0, nextCursor: null }),
      ]);
      if (ticket !== generation.current) return;
      const active = workspaceRows.find((w) => w.id === workspaceId) || workspaceRows[0];
      if (!workspaceId && active) {
        setWorkspaceId(active.id);
        setWorkspaceName(active.name);
        return;
      }
      setWorkspaceName(workspaceRows.find((w) => w.id === workspaceId)?.name || '');
      setStatus(state);
      setSessions(list.filter((row) => ['native_capture', 'har_import'].includes(String(row.payload.source))));
      setRows(page.rows);
      setTotal(page.total);
      setNextCursor(page.nextCursor);
      setMessage('');
    } catch (e) {
      if (ticket === generation.current) setMessage(bridgeError(e).message);
    } finally {
      if (ticket === generation.current) setLoading(false);
    }
  }, [workspaceId, session, query, cursor]);

  useEffect(() => {
    // A new workspace starts a fresh session and cursor chain.
    setSession('');
    setCursor(null);
    setCursorStack([]);
    bodyGeneration.current++;
    setSelectedRow(null);
    setSelected(null);
    setBody('');
    setInspectorTab('detail');
  }, [workspaceId]);

  useEffect(() => {
    void reload();
    return () => {
      generation.current++;
    };
  }, [reload]);

  useEffect(() => {
    let disposed = false;
    let stop: (() => void) | undefined;
    let timer: ReturnType<typeof setTimeout> | undefined;
    void bridge
      .onRevision((event) => {
        if (event.kind === 'flow' || event.kind === 'session') {
          clearTimeout(timer);
          timer = setTimeout(() => void reload(), 200);
        }
      })
      .then((fn) => {
        if (disposed) fn();
        else stop = fn;
      });
    return () => {
      disposed = true;
      stop?.();
      clearTimeout(timer);
    };
  }, [reload]);

  async function inspect(row: FlowIndexRow) {
    setSelectedRow(row);
    setSelected(null);
    setBody('');
    setInspectorTab('detail');
    const ticket = ++bodyGeneration.current;
    setBodyLoading(true);
    try {
      const entity = await bridge.command('entity_get', { workspaceId, id: row.id });
      if (ticket !== bodyGeneration.current) return;
      setSelected(entity);
      const ref = entity.payload.responseBody as unknown as BodyReference | null;
      if (!ref?.id) return;
      const chunk = await bridge.command('body_read', { workspaceId: entity.workspaceId, id: ref.id, offset: 0, length: 65536 });
      if (ticket === bodyGeneration.current) {
        const bytes = Uint8Array.from(atob(chunk.data), (v) => v.charCodeAt(0));
        setBody(new TextDecoder().decode(bytes) + (chunk.eof ? '' : '\n[Preview truncated; use Save body for original bytes]'));
      }
    } catch (e) {
      if (ticket === bodyGeneration.current) setBody(bridgeError(e).message);
    } finally {
      if (ticket === bodyGeneration.current) setBodyLoading(false);
    }
  }

  const pageNumber = cursorStack.length + 1;
  const pageCount = Math.max(1, Math.ceil(total / FLOW_PAGE));
  const empty = !loading && total === 0;

  return (
    <section className="native-traffic" aria-busy={loading || bodyLoading}>
      <div className="native-traffic-toolbar">
        <SearchField label="Search native flows" placeholder="Search captured flows (method, URL, status)" value={query} onChange={(value) => { setQuery(value); setCursor(null); setCursorStack([]); }} />
        <SelectField label="Native session" value={session} onChange={(value) => { setSession(value); setCursor(null); setCursorStack([]); }} options={[{ value: '', label: 'All sessions' }, ...sessions.map((s) => ({ value: s.id, label: s.name }))]} />
        <Button disabled={!cursorStack.length || loading} onClick={() => {
          const previous = cursorStack[cursorStack.length - 1] ?? null;
          setCursorStack((stack) => stack.slice(0, -1));
          setCursor(previous);
        }}>Previous</Button>
        <span>Page {pageNumber} of {pageCount}</span>
        <Button disabled={!nextCursor || loading} onClick={() => {
          if (!nextCursor) return;
          setCursorStack((stack) => [...stack, cursor]);
          setCursor(nextCursor);
        }}>Next</Button>
        <Button onClick={() => void reload()}>Refresh</Button>
        <Button onClick={onConfigure}>Capture setup</Button>
      </div>
      <p role="status" className="native-traffic-status">
        {message || (loading ? 'Reading flow index…' : `${rows.length} of ${total} flows · page ${pageNumber} of ${pageCount} · ${sessions.length} sessions loaded${workspaceName ? ` · ${workspaceName}` : ''}${status?.state === 'recording' ? ' · recording' : ''}`)}
      </p>
      <p className="native-traffic-hint">Compact index only: headers, timing detail and body bytes load when you open a flow. Search and session filters run in SQLite.</p>
      {empty ? (
        <div className="native-traffic-empty">
          <p className="native-traffic-empty-title">{workspaceId ? 'No captured flows match this view. Samples are not included.' : 'No workspace selected. Native capture needs a workspace.'}</p>
          <ul>
            <li><button onClick={onConfigure}>Start Recording <kbd>Ctrl+G</kbd></button></li>
            <li><button onClick={onNewRequest}>Create REST API <kbd>Ctrl+T</kbd></button></li>
            <li><button onClick={onOpenFile}>Open File <kbd>Ctrl+O</kbd></button></li>
          </ul>
          <p className="native-traffic-hint">Capture setup, certificates and packet tools live in their dialogs. This page only shows real capture data.</p>
        </div>
      ) : (
        <div className={`native-traffic-split${direction === 'vertical' ? ' vertical' : ''}`}>
          <div className="native-traffic-table-wrap">
            <table>
              <thead><tr><th>Started</th><th>Method</th><th>URL</th><th>Status</th><th>Protocol</th><th>Duration</th><th>App</th></tr></thead>
              <tbody>
                {rows.map((row) => (
                  <tr key={row.id} className={selectedRow?.id === row.id ? 'selected' : undefined}>
                    <td>{typeof row.startedAt === 'number' ? new Date(row.startedAt).toLocaleTimeString() : '—'}</td>
                    <td>{row.method}</td>
                    <td><button onClick={() => void inspect(row)}>{row.url}</button></td>
                    <td>{row.error ? 'Error' : row.status ?? '—'}</td>
                    <td>{row.protocol ?? row.kind}</td>
                    <td>{row.durationMs == null ? '—' : `${Math.round(row.durationMs)} ms`}</td>
                    <td>{row.app ?? '—'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          {selectedRow && (
            <aside className="native-traffic-inspector">
              <div className="native-inspector-head">
                <Button size="sm" onClick={() => { setSelectedRow(null); setSelected(null); setBodyLoading(false); bodyGeneration.current++; }}>Close inspector</Button>
                <Button size="sm" disabled={bodyLoading} onClick={() => void inspect(selectedRow)}>Refresh</Button>
              </div>
              <h3>{selectedRow.method} {selectedRow.url}</h3>
              <div className="native-inspector-tabs" role="tablist" aria-label="Native flow inspector">
                {(['detail', 'frames', 'events'] as const).map((id) => (
                  <button key={id} type="button" role="tab" aria-selected={inspectorTab === id} className={inspectorTab === id ? 'active' : ''} onClick={() => setInspectorTab(id)}>
                    {id === 'detail' ? 'Detail' : id === 'frames' ? 'Frames' : 'SSE'}
                  </button>
                ))}
              </div>
              {inspectorTab === 'detail' && <>
                {selected ? <pre>{JSON.stringify({ ...selected.payload, responseBody: undefined }, null, 2)}</pre> : <p>{bodyLoading ? 'Loading flow detail…' : 'Detail unavailable.'}</p>}
                <h4>Body preview</h4>
                <pre aria-busy={bodyLoading}>{bodyLoading ? 'Loading body preview…' : body || 'No response body'}</pre>
                {body && selected && <Button disabled={bodyLoading} onClick={() => stageDecoderInput({ data: body.split('\n[Preview truncated;')[0], sourceUrl: String(selected.payload.url ?? selectedRow.url ?? '') })}>Send body preview to Decoder</Button>}
              </>}
              {inspectorTab === 'frames' && (
                <StreamFrames workspaceId={workspaceId} flowId={selectedRow.id} stream="websocket" active />
              )}
              {inspectorTab === 'events' && (
                <StreamFrames workspaceId={workspaceId} flowId={selectedRow.id} stream="sse" active />
              )}
            </aside>
          )}
        </div>
      )}
    </section>
  );
}
