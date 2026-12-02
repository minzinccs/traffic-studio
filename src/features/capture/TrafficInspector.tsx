import { UiText } from '../localization';
import { Button } from '../../shell/Button';
import { useEffect, useState } from 'react';
import { ArrowDownToLine, X } from 'lucide-react';
import type { Flow, FlowDetail } from '../../domain/types';
import { getFlowDetail } from '../../bridge/mockBridge';
import './inspectorResize.css';
import { FlowAnnotations } from './FlowAnnotations';
import { MessagePane } from './MessagePane';
import { StreamFrames } from './StreamFrames';

type Tab = 'summary' | 'headers' | 'body' | 'raw' | 'timeline' | 'cookies' | 'tls' | 'frames' | 'events' | 'trace';
// Five primary tabs stay visible; the specialist panels are opt-in through Customize tabs.
const tabs: { id: Tab; label: string }[] = [
  { id: 'summary', label: 'Summary' },
  { id: 'headers', label: 'Headers' },
  { id: 'body', label: 'Body' },
  { id: 'raw', label: 'Raw' },
  { id: 'timeline', label: 'Timeline' },
  { id: 'cookies', label: 'Cookies' },
  { id: 'tls', label: 'TLS' },
  { id: 'frames', label: 'Frames' },
  { id: 'events', label: 'SSE' },
  { id: 'trace', label: 'Trace' },
];
const tabIds = tabs.map((item) => item.id);
const defaultHiddenTabs: Tab[] = ['cookies', 'tls', 'frames', 'events', 'trace'];

function readTabOrder(): Tab[] {
  try {
    const saved = JSON.parse(localStorage.getItem('traffic-studio-inspector-tabs-v2') ?? 'null');
    if (!Array.isArray(saved)) return tabIds;
    const valid = saved.filter((id: unknown): id is Tab => tabIds.includes(id as Tab));
    return [...new Set(valid), ...tabIds.filter((id) => !valid.includes(id))];
  } catch { return tabIds; }
}

function readHiddenTabs(): Tab[] {
  try {
    const saved = JSON.parse(localStorage.getItem('traffic-studio-inspector-hidden-tabs-v2') ?? 'null');
    if (!Array.isArray(saved)) return defaultHiddenTabs;
    return saved.filter((id: unknown): id is Tab => id !== 'summary' && tabIds.includes(id as Tab));
  } catch { return defaultHiddenTabs; }
}

export function TrafficInspector({ flow, onClose, flash, detailOverride, onExport, source = 'Sample traffic', onProtocols, onCertificate, native }: {
  flow: Flow | undefined;
  onClose: () => void;
  flash: (m: string) => void;
  detailOverride?: FlowDetail;
  onExport?: () => void;
  source?: string;
  onProtocols?: () => void;
  onCertificate?: () => void;
  /** Set for a captured native flow; frames then come from SQLite instead of the preview fixture. */
  native?: { workspaceId: string; flowId: string };
}) {
  const [paneMode, setPaneMode] = useState<'normal' | 'collapsed' | 'maximized'>('normal');
  const [menu, setMenu] = useState(false);
  const [customize, setCustomize] = useState(false);
  const [tabOrder, setTabOrder] = useState<Tab[]>(readTabOrder);
  const [hiddenTabs, setHiddenTabs] = useState<Tab[]>(readHiddenTabs);
  const [tab, setTab] = useState<Tab>('summary');
  useEffect(() => {
    localStorage.setItem('traffic-studio-inspector-tabs-v2', JSON.stringify(tabOrder));
    localStorage.setItem('traffic-studio-inspector-hidden-tabs-v2', JSON.stringify(hiddenTabs));
    if (hiddenTabs.includes(tab)) setTab('summary');
  }, [tabOrder, hiddenTabs, tab]);
  const [width, setWidth] = useState(() => {
    const saved = Number(localStorage.getItem('traffic-studio-inspector-width'));
    return saved >= 280 && saved <= 650 ? saved : 360;
  });
  useEffect(() => { localStorage.setItem('traffic-studio-inspector-width', String(width)); }, [width]);

  const startResize = (event: React.PointerEvent<HTMLDivElement>) => {
    event.preventDefault(); const start = event.clientX; const initial = width;
    const move = (next: PointerEvent) => setWidth(Math.min(650, Math.max(280, initial + start - next.clientX)));
    const stop = () => { window.removeEventListener('pointermove', move); window.removeEventListener('pointerup', stop); };
    window.addEventListener('pointermove', move); window.addEventListener('pointerup', stop);
  };

  if (!flow) return null;
  const detail = detailOverride ?? getFlowDetail(flow.id);
  const total = detail ? detail.timeline.reduce((sum, p) => sum + p.ms, 0) : flow.duration;
  const requestRaw = detail ? `${flow.method} ${detail.url}\n${detail.requestHeaders.map((header) => `${header.key}: ${header.value}`).join('\n')}${detail.requestBody ? `\n\n${detail.requestBody}` : ''}` : '';
  const responseRaw = detail ? `PREVIEW RESPONSE ${flow.status}\n${detail.responseHeaders.map((header) => `${header.key}: ${header.value}`).join('\n')}${detail.responseBody ? `\n\n${detail.responseBody}` : ''}` : '';

  return <div className="inspector-shell" data-maximized={paneMode === 'maximized'} style={{ width: paneMode === 'maximized' ? '100%' : width }}>
    <div className="inspector-resizer" role="separator" aria-label="Resize inspector" aria-orientation="vertical" aria-valuenow={width} aria-valuemin={280} aria-valuemax={650} tabIndex={0} onPointerDown={startResize} onDoubleClick={() => setWidth(360)} onKeyDown={(event) => { if (event.key === 'ArrowLeft') setWidth((value) => Math.min(650, value + 16)); if (event.key === 'ArrowRight') setWidth((value) => Math.max(280, value - 16)); }} />
    <aside className="inspector">
      <div className="inspector-title">
        <div><span className="eyebrow">REQUEST #{flow.id}</span><h2>{flow.method} {flow.path}</h2></div>
        <button className="icon-button" aria-label="Inspector options" onClick={() => setMenu(v => !v)}>⋯</button>
        {menu && <div className="inspector-options" role="group" aria-label="Inspector layout">
          <button onClick={() => { setPaneMode('collapsed'); setMenu(false); }}><UiText text={"Collapse"} /></button>
          <button onClick={() => { setPaneMode('normal'); setMenu(false); }}><UiText text={"Expand"} /></button>
          <button onClick={() => { setPaneMode('maximized'); setMenu(false); }}><UiText text={"Maximize"} /></button>
          <button disabled title="Requires a native window bridge"><UiText text={"Detach window"} /></button>
          <button onClick={() => { setCustomize(v => !v); setMenu(false); }} aria-expanded={customize}><UiText text={"Customize tabs"} /></button>
        </div>}
        <button className="icon-button" aria-label="Close inspector" onClick={onClose} title="Close inspector"><X size={17} /></button>
      </div>
      <div className="inspector-tabs">
        {tabOrder.filter(id => !hiddenTabs.includes(id)).map(id => tabs.find(t => t.id === id)!).map((t) => <button key={t.id} className={tab === t.id ? 'active' : ''} onClick={() => setTab(t.id)}>{t.label}</button>)}
        <span className="inspector-flag">{native ? 'NATIVE' : detailOverride ? 'LOCAL PREVIEW' : 'SAMPLE'}</span>
      </div>
      {customize && <section className="inspector-tab-customizer" aria-label="Customize inspector tabs">
        <strong><UiText text={"Inspector tabs"} /></strong>
        <p>Summary stays available. Order and visibility are saved in this browser.</p>
        {tabOrder.map((id, index) => <div key={id}>
          <label><input type="checkbox" disabled={id === 'summary'} checked={!hiddenTabs.includes(id)} onChange={e => setHiddenTabs(v => e.target.checked ? v.filter(t => t !== id) : [...v, id])} />{tabs.find(t => t.id === id)!.label}</label>
          <button type="button" aria-label={`Move ${id} tab up`} disabled={index === 0} onClick={() => setTabOrder(v => { const next = [...v]; [next[index - 1], next[index]] = [next[index], next[index - 1]]; return next; })}>↑</button>
          <button type="button" aria-label={`Move ${id} tab down`} disabled={index === tabOrder.length - 1} onClick={() => setTabOrder(v => { const next = [...v]; [next[index + 1], next[index]] = [next[index], next[index + 1]]; return next; })}>↓</button>
        </div>)}
        <button type="button" onClick={() => { setTabOrder(tabIds); setHiddenTabs(defaultHiddenTabs); }}><UiText text={"Reset tabs"} /></button>
        <button type="button" onClick={() => setCustomize(false)}><UiText text={"Done"} /></button>
      </section>}
      <div className="inspector-body" hidden={paneMode === 'collapsed'} key={`${flow.id}-${tab}`}>
        {!detail && <div className="no-results">No detail available for this sample request.</div>}

        {detail && tab === 'summary' && <>
          <div className="inspector-summary">
            <div className="detail-label">GENERAL</div>
            <Detail label="Host" value={flow.host} />
            <Detail label="Method" value={flow.method} />
            <Detail label="Status" value={String(flow.status)} />
            <Detail label="Scheme" value={detail.scheme.toUpperCase()} />
            <Detail label="Duration" value={`${flow.duration} ms`} />
            <Detail label="Content type" value={flow.type} />
            <Detail label="Device" value={detail.device} />
            <Detail label="App" value={detail.app} />
            <div className="detail-label section-gap">RESPONSE</div>
            <Detail label="Result" value={flow.status >= 400 ? 'Error response' : 'Completed sample'} />
            <Detail label="Size" value={flow.size} />
            <div className="detail-label section-gap">RAW URL</div>
            <div className="raw-url">{detail.url}</div>
            {detail.query.length > 0 && <div className="detail-label section-gap">QUERY</div>}
            {detail.query.map((q) => <div className="kv-row" key={q.key}><span className="kv-key">{q.key}</span><span className="kv-val">{q.value}</span></div>)}
            <FlowAnnotations key={`${source}:${flow.id}`} id={flow.id} source={source} />
          </div>
          <MessagePane
            dataLabel={detailOverride ? 'LOCAL PREVIEW' : 'SAMPLE'}
            label="Response"
            raw={responseRaw}
            headers={detail.responseHeaders}
            body={detail.responseBody ?? ''}
            bodyBase64={detail.responseBodyBase64}
            mimeType={flow.type.split(';')[0].trim()}
            mode="body"
            flash={flash}
          />
        </>}

        {detail && (tab === 'headers' || tab === 'body' || tab === 'raw') && <>
          <MessagePane
            dataLabel={detailOverride ? 'LOCAL PREVIEW' : 'SAMPLE'}
            key={`${flow.id}-request-${tab}`}
            label="Request"
            raw={requestRaw}
            headers={detail.requestHeaders}
            body={detail.requestBody ?? ''}
            mode={tab}
            flash={flash}
          />
          <MessagePane
            dataLabel={detailOverride ? 'LOCAL PREVIEW' : 'SAMPLE'}
            key={`${flow.id}-response-${tab}`}
            label="Response"
            raw={responseRaw}
            headers={detail.responseHeaders}
            body={detail.responseBody ?? ''}
            bodyBase64={detail.responseBodyBase64}
            mimeType={flow.type.split(';')[0].trim()}
            mode={tab}
            flash={flash}
          />
        </>}

        {detail && tab === 'timeline' && <>
          <div className="detail-label">WATERFALL</div>
          <div className="timeline">
            {detail.timeline.length === 0 && <p className="no-results">No timing phases recorded in this preview.</p>}
            {detail.timeline.map((phase) => <div className="timeline-row" key={phase.label}>
              <span className="timeline-label">{phase.label}</span>
              <span className="timeline-track"><span className="timeline-seg" style={{ width: `${(phase.ms / total) * 100}%` }} /></span>
              <span className="timeline-ms">{phase.ms} ms</span>
            </div>)}
          </div>
          <div className="detail-label section-gap">TOTAL</div>
          <div className="timeline-total">{total} ms</div>
          <div className="detail-label section-gap">EXPORT</div>
          <Button onClick={onExport} disabled={!onExport} title="Export local preview data"><ArrowDownToLine size={15} /> Export as HAR</Button>
        </>}

        {detail && tab === 'cookies' && <>
          <div className="detail-label">COOKIE HEADERS · PREVIEW</div>
          {detail && [...detail.requestHeaders, ...detail.responseHeaders].filter(h => /^(cookie|set-cookie)$/i.test(h.key)).length
            ? [...detail.requestHeaders, ...detail.responseHeaders].filter(h => /^(cookie|set-cookie)$/i.test(h.key)).map((h, i) => <div className="kv-row" key={i}><span className="kv-key">{h.key}</span><span className="kv-val">{h.value}</span></div>)
            : <p className="no-results">No cookie headers recorded. Credential headers are excluded from local HAR/session saves.</p>}
        </>}
        {tab === 'tls' && <>
          <div className="detail-label">TLS / CERTIFICATE</div>
          <p>Scheme: {flow.scheme ?? 'Unknown'}</p>
          <p className="no-results">TLS version, cipher, certificate chain and fingerprint are unavailable in this fixture. No certificate or trust status is inferred.</p>
          <Button onClick={onCertificate}>Certificate configuration preview</Button>
        </>}
        {(tab === 'frames' || tab === 'events') && (native ? <>
          <div className="detail-label">{tab === 'frames' ? 'WEBSOCKET FRAMES · CAPTURED' : 'SSE EVENTS · CAPTURED'}</div>
          <StreamFrames
            key={`${native.workspaceId}:${native.flowId}:${tab}`}
            workspaceId={native.workspaceId}
            flowId={native.flowId}
            stream={tab === 'frames' ? 'websocket' : 'sse'}
          />
        </> : <>
          <p className="no-results">No {tab === 'frames' ? 'WebSocket frames' : 'SSE events'} recorded for this preview flow.</p>
          <Button onClick={onProtocols}>Open WebSocket / SSE mock</Button>
        </>)}
        {tab === 'trace' && <>
          <div className="detail-label">INTERCEPTOR TRACE / CONSOLE / TRAILERS</div>
          <p className="no-results">No execution trace, script logs, early hints or trailers in this fixture. Rule scripts are drafts and are never executed.</p>
        </>}
      </div>
    </aside>
  </div>;
}

function Detail({ label, value }: { label: string; value: string }) {
  return <div className="detail-row"><span>{label}</span><span>{value}</span></div>;
}