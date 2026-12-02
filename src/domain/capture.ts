export type CaptureStatus={state:'stopped'|'recording'|'error';workspaceId:string|null;sessionId:string|null;port:number|null;message:string};
export type CaptureEngine='sidecar'|'rust';
/** Compact metadata returned by `flow_index`; headers and bodies stay on disk. */
export type FlowIndexRow={
  id:string;
  startedAt:number|null;
  method:string;
  url:string;
  status:number|null;
  error:boolean;
  protocol:string|null;
  durationMs:number|null;
  sizeBytes:number|null;
  app:string|null;
  sessionId:string;
  kind:string;
  updatedAt:number;
};
export type FlowIndexPage={rows:FlowIndexRow[];total:number;nextCursor:string|null};
/** One captured WebSocket message or server-sent event (`type:"frame"`). */
export type FrameRow={
  id:string;
  flowId:string;
  stream:'websocket'|'sse'|string;
  direction:'request'|'response'|string;
  opcode:number;
  timestamp:number|null;
  event:string|null;
  lastEventId:string|null;
  body:import('./workspace').BodyReference|null;
};
export type FlowFramesPage={frames:FrameRow[];total:number};
