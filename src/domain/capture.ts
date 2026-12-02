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
