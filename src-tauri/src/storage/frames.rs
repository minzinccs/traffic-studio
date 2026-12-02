use super::*;

/// One captured streaming frame (WebSocket message or server-sent event).
///
/// Frames are stored as `kind='flow'` entities whose payload carries
/// `type:"frame"` and the parent `flowId`, so the compact flow index never
/// shows them as requests. The payload body (when present) is a normal
/// `BodyReference` resolved through `body_read`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameRow {
    pub id: String,
    pub flow_id: String,
    pub stream: String,
    pub direction: String,
    pub opcode: i64,
    pub timestamp: Option<i64>,
    pub event: Option<String>,
    pub last_event_id: Option<String>,
    pub body: Option<Value>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowFramesPage {
    pub frames: Vec<FrameRow>,
    pub total: i64,
}

#[derive(Debug)]
pub struct FlowFramesInput {
    pub workspace_id: String,
    pub flow_id: String,
    pub limit: u32,
    pub offset: u32,
}

const FRAME_COLUMNS: &str = "e.id, \
    COALESCE(CAST(json_extract(e.payload,'$.flowId') AS TEXT), ''), \
    COALESCE(CAST(json_extract(e.payload,'$.stream') AS TEXT), ''), \
    COALESCE(CAST(json_extract(e.payload,'$.direction') AS TEXT), ''), \
    CAST(json_extract(e.payload,'$.opcode') AS INTEGER), \
    CAST(json_extract(e.payload,'$.timestamp') AS INTEGER), \
    CAST(json_extract(e.payload,'$.event') AS TEXT), \
    CAST(json_extract(e.payload,'$.lastEventId') AS TEXT), \
    json_extract(e.payload,'$.body')";

const FRAME_SCOPE: &str = "e.workspace_id=?1 AND e.kind='flow' \
    AND json_extract(e.payload,'$.type')='frame' \
    AND json_extract(e.payload,'$.flowId')=?2";

fn parse_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FrameRow> {
    let payload: Option<String> = row.get(8)?;
    let body = payload
        .map(|text| serde_json::from_str::<Value>(&text))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(FrameRow {
        id: row.get(0)?,
        flow_id: row.get(1)?,
        stream: row.get(2)?,
        direction: row.get(3)?,
        opcode: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
        timestamp: row.get(5)?,
        event: row.get(6)?,
        last_event_id: row.get(7)?,
        body,
    })
}

impl Database {
    /// Frames for one parent flow, oldest first. `flow_index` deliberately
    /// excludes frame entities, so this is the only paged frame reader.
    pub fn flow_frames(&self, input: FlowFramesInput) -> ApiResult<FlowFramesPage> {
        let flow_id = input.flow_id.trim();
        if flow_id.is_empty() || flow_id.len() > 64 {
            return Err(ApiError::new("validation", "Invalid flow id."));
        }
        let limit = input.limit.clamp(1, 500);
        let connection = self.lock()?;
        Self::require_workspace(&connection, &input.workspace_id)?;
        let total: i64 = connection.query_row(
            &format!("SELECT COUNT(*) FROM entities e WHERE {FRAME_SCOPE}"),
            params![input.workspace_id, flow_id],
            |row| row.get(0),
        )?;
        if total == 0 {
            return Ok(FlowFramesPage {
                frames: Vec::new(),
                total,
            });
        }
        let mut query = connection.prepare(&format!(
            "SELECT {FRAME_COLUMNS} FROM entities e WHERE {FRAME_SCOPE} \
             ORDER BY e.rowid ASC LIMIT ?3 OFFSET ?4"
        ))?;
        let frames = query
            .query_map(
                params![input.workspace_id, flow_id, limit, input.offset],
                parse_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(FlowFramesPage { frames, total })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame_entity(db: &Database, workspace: &str, id: &str, payload: Value) {
        let connection = db.lock().unwrap();
        connection
            .execute(
                "INSERT INTO entities(workspace_id,id,kind,name,schema_version,revision,payload,updated_at) \
                 VALUES(?1,?2,'flow',?3,1,1,?4,?5)",
                params![
                    workspace,
                    id,
                    if payload["stream"] == "sse" {
                        "SSE event"
                    } else {
                        "WebSocket frame"
                    },
                    serde_json::to_string(&payload).unwrap(),
                    now()
                ],
            )
            .unwrap();
    }

    #[test]
    fn frames_are_paged_in_insertion_order_and_scoped_to_the_flow() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(directory.path()).unwrap();
        let workspace = db.create_workspace("frames fixture").unwrap();
        for index in 0..5 {
            frame_entity(
                &db,
                &workspace.id,
                &format!("frame-{index}"),
                json!({
                    "type": "frame",
                    "flowId": "flow-a",
                    "stream": "websocket",
                    "direction": if index % 2 == 0 { "request" } else { "response" },
                    "opcode": 1,
                    "timestamp": 1000 + index,
                    "body": {"workspaceId": workspace.id, "id": "blob-1", "sha256": "x", "size": 2, "mimeType": "application/octet-stream"},
                    "sessionId": "session",
                    "source": "native_capture",
                }),
            );
        }
        // A frame of another flow and a non-frame flow must not leak in.
        frame_entity(
            &db,
            &workspace.id,
            "frame-other",
            json!({"type":"frame","flowId":"flow-b","stream":"sse","direction":"response","opcode":1,"event":"tick","timestamp":2000}),
        );
        let connection = db.lock().unwrap();
        connection
            .execute(
                "INSERT INTO entities(workspace_id,id,kind,name,schema_version,revision,payload,updated_at) \
                 VALUES(?1,'flow-real','flow','Captured request',1,1,?2,?3)",
                params![
                    workspace.id,
                    serde_json::to_string(&json!({"type":"flow","method":"GET","url":"http://example.test/","source":"native_capture","sessionId":"session"})).unwrap(),
                    now()
                ],
            )
            .unwrap();
        drop(connection);

        let first = db
            .flow_frames(FlowFramesInput {
                workspace_id: workspace.id.clone(),
                flow_id: "flow-a".into(),
                limit: 3,
                offset: 0,
            })
            .unwrap();
        assert_eq!(first.total, 5);
        assert_eq!(
            first
                .frames
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["frame-0", "frame-1", "frame-2"]
        );
        assert_eq!(first.frames[0].direction, "request");
        assert!(first.frames[0].body.is_some());

        let second = db
            .flow_frames(FlowFramesInput {
                workspace_id: workspace.id.clone(),
                flow_id: "flow-a".into(),
                limit: 3,
                offset: 3,
            })
            .unwrap();
        assert_eq!(
            second
                .frames
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["frame-3", "frame-4"]
        );

        let sse = db
            .flow_frames(FlowFramesInput {
                workspace_id: workspace.id,
                flow_id: "flow-b".into(),
                limit: 10,
                offset: 0,
            })
            .unwrap();
        assert_eq!(sse.total, 1);
        assert_eq!(sse.frames[0].event.as_deref(), Some("tick"));
        assert!(sse.frames[0].body.is_none());
    }

    #[test]
    fn frame_query_rejects_a_bad_flow_id() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(directory.path()).unwrap();
        let workspace = db.create_workspace("frames fixture").unwrap();
        let error = db
            .flow_frames(FlowFramesInput {
                workspace_id: workspace.id,
                flow_id: "  ".into(),
                limit: 10,
                offset: 0,
            })
            .unwrap_err();
        assert_eq!(error.code, "validation");
    }
}
