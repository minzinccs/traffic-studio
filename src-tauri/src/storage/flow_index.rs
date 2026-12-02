use super::search::{escape_like, fts_match_expression};
use super::*;

/// A compact flow row: enough to render a traffic-table line without loading
/// headers or body references. `entity_get` remains the on-demand full read.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowIndexRow {
    pub id: String,
    pub started_at: Option<i64>,
    pub method: String,
    pub url: String,
    pub status: Option<i64>,
    pub error: bool,
    pub protocol: Option<String>,
    pub duration_ms: Option<f64>,
    pub size_bytes: Option<i64>,
    pub app: Option<String>,
    pub session_id: String,
    pub kind: String,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowIndexPage {
    pub rows: Vec<FlowIndexRow>,
    pub total: i64,
    /// Opaque `(updatedAt,id)` cursor for the next page; `null` at the end.
    pub next_cursor: Option<String>,
}

#[derive(Debug)]
pub struct FlowIndexInput {
    pub workspace_id: String,
    pub query: Option<String>,
    pub session_id: Option<String>,
    pub limit: u32,
    pub offset: u32,
    pub cursor: Option<String>,
}

const FLOW_INDEX_COLUMNS: &str = "e.id, \
    CAST(json_extract(e.payload,'$.startedAt') AS INTEGER), \
    COALESCE(CAST(json_extract(e.payload,'$.method') AS TEXT), CAST(json_extract(e.payload,'$.request.method') AS TEXT), ''), \
    COALESCE(CAST(json_extract(e.payload,'$.url') AS TEXT), CAST(json_extract(e.payload,'$.request.url') AS TEXT), ''), \
    CAST(COALESCE(json_extract(e.payload,'$.status'), json_extract(e.payload,'$.response.status')) AS INTEGER), \
    CASE WHEN json_extract(e.payload,'$.error') IS NULL OR json_extract(e.payload,'$.error') = '' THEN 0 ELSE 1 END, \
    CAST(json_extract(e.payload,'$.protocol') AS TEXT), \
    CAST(json_extract(e.payload,'$.durationMs') AS REAL), \
    CAST(json_extract(e.payload,'$.responseBody.size') AS INTEGER), \
    CAST(json_extract(e.payload,'$.app') AS TEXT), \
    COALESCE(CAST(json_extract(e.payload,'$.sessionId') AS TEXT), ''), \
    COALESCE(CAST(json_extract(e.payload,'$.type') AS TEXT), 'flow'), \
    e.updated_at";

const FLOW_INDEX_SCOPE: &str = "e.workspace_id=?1 AND e.kind='flow' \
    AND json_extract(e.payload,'$.source') IN ('native_capture','har_import') \
    AND json_extract(e.payload,'$.type') IN ('flow','paused')";

fn parse_cursor(cursor: Option<&str>) -> ApiResult<(Option<i64>, Option<String>)> {
    let Some(raw) = cursor else {
        return Ok((None, None));
    };
    let (updated, id) = raw
        .split_once(':')
        .ok_or_else(|| ApiError::new("validation", "Invalid flow cursor."))?;
    let updated: i64 = updated
        .parse()
        .map_err(|_| ApiError::new("validation", "Invalid flow cursor."))?;
    if id.is_empty() || id.len() > 64 {
        return Err(ApiError::new("validation", "Invalid flow cursor."));
    }
    Ok((Some(updated), Some(id.to_string())))
}

fn parse_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FlowIndexRow> {
    Ok(FlowIndexRow {
        id: row.get(0)?,
        started_at: row.get(1)?,
        method: row.get(2)?,
        url: row.get(3)?,
        status: row.get(4)?,
        error: row.get::<_, i64>(5)? != 0,
        protocol: row.get(6)?,
        duration_ms: row.get(7)?,
        size_bytes: row.get(8)?,
        app: row.get(9)?,
        session_id: row.get(10)?,
        kind: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

fn finish_page(mut rows: Vec<FlowIndexRow>, total: i64, limit: u32) -> FlowIndexPage {
    // One extra row was requested, so a full page only exposes `next_cursor`
    // when another row actually exists (no empty trailing page).
    let has_more = rows.len() as u32 > limit;
    if has_more {
        rows.truncate(limit as usize);
    }
    let next_cursor = if has_more {
        rows.last()
            .map(|row| format!("{}:{}", row.updated_at, row.id))
    } else {
        None
    };
    rows.shrink_to_fit();
    FlowIndexPage {
        rows,
        total,
        next_cursor,
    }
}

impl Database {
    pub fn flow_index(&self, input: FlowIndexInput) -> ApiResult<FlowIndexPage> {
        let query = input
            .query
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(query) = query {
            if query.chars().count() > 256 {
                return Err(ApiError::new(
                    "validation",
                    "Search text must contain 1-256 characters.",
                ));
            }
        }
        let session = input.session_id.filter(|value| !value.is_empty());
        if let Some(session) = session.as_deref() {
            valid_id(session)?;
        }
        let limit = input.limit.clamp(1, 2000);
        let (cursor_updated, cursor_id) = parse_cursor(input.cursor.as_deref())?;
        let offset = if input.cursor.is_some() {
            0
        } else {
            input.offset
        };
        let connection = self.lock()?;
        Self::require_workspace(&connection, &input.workspace_id)?;
        if let Some(query) = query {
            if let Some(match_query) = fts_match_expression(query) {
                if let Some(page) = self.index_filtered_fts(
                    &connection,
                    &input.workspace_id,
                    session.as_deref(),
                    &match_query,
                    cursor_updated,
                    cursor_id.as_deref(),
                    limit,
                    offset,
                )? {
                    return Ok(page);
                }
            }
            let like = format!("%{}%", escape_like(query));
            return self.index_filtered_like(
                &connection,
                &input.workspace_id,
                session.as_deref(),
                &like,
                cursor_updated,
                cursor_id.as_deref(),
                limit,
                offset,
            );
        }
        let total: i64 = connection.query_row(
            &format!(
                "SELECT COUNT(*) FROM entities e WHERE {FLOW_INDEX_SCOPE} \
                 AND (?2 IS NULL OR json_extract(e.payload,'$.sessionId')=?2)"
            ),
            params![input.workspace_id, session],
            |row| row.get(0),
        )?;
        let sql = format!(
            "SELECT {FLOW_INDEX_COLUMNS} FROM entities e WHERE {FLOW_INDEX_SCOPE} \
             AND (?2 IS NULL OR json_extract(e.payload,'$.sessionId')=?2) \
             AND (?3 IS NULL OR e.updated_at < ?3 OR (e.updated_at = ?3 AND e.id > ?4)) \
             ORDER BY e.updated_at DESC, e.id LIMIT ?5 OFFSET ?6"
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement
            .query_map(
                params![
                    input.workspace_id,
                    session,
                    cursor_updated,
                    cursor_id,
                    limit as i64 + 1,
                    offset as i64
                ],
                parse_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(finish_page(rows, total, limit))
    }

    #[allow(clippy::too_many_arguments)]
    fn index_filtered_fts(
        &self,
        connection: &Connection,
        workspace: &str,
        session: Option<&str>,
        match_query: &str,
        cursor_updated: Option<i64>,
        cursor_id: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> ApiResult<Option<FlowIndexPage>> {
        let total: i64 = match connection.query_row(
            "SELECT COUNT(*) FROM flow_search s JOIN flow_search_fts f ON f.rowid=s.rowid \
             JOIN entities e ON e.workspace_id=s.workspace_id AND e.id=s.flow_id \
             WHERE s.workspace_id=?1 AND (?2 IS NULL OR s.session_id=?2) \
             AND flow_search_fts MATCH ?3",
            params![workspace, session, match_query],
            |row| row.get(0),
        ) {
            Ok(total) => total,
            Err(_) => return Ok(None),
        };
        let sql = format!(
            "SELECT {FLOW_INDEX_COLUMNS} FROM flow_search s \
             JOIN flow_search_fts f ON f.rowid=s.rowid \
             JOIN entities e ON e.workspace_id=s.workspace_id AND e.id=s.flow_id \
             WHERE s.workspace_id=?1 AND (?2 IS NULL OR s.session_id=?2) \
             AND flow_search_fts MATCH ?3 \
             AND (?4 IS NULL OR e.updated_at < ?4 OR (e.updated_at = ?4 AND e.id > ?5)) \
             ORDER BY e.updated_at DESC, e.id LIMIT ?6 OFFSET ?7"
        );
        let mut statement = match connection.prepare(&sql) {
            Ok(statement) => statement,
            Err(_) => return Ok(None),
        };
        let rows = match statement
            .query_map(
                params![
                    workspace,
                    session,
                    match_query,
                    cursor_updated,
                    cursor_id,
                    limit as i64 + 1,
                    offset as i64
                ],
                parse_row,
            )
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        {
            Ok(rows) => rows,
            Err(_) => return Ok(None),
        };
        Ok(Some(finish_page(rows, total, limit)))
    }

    #[allow(clippy::too_many_arguments)]
    fn index_filtered_like(
        &self,
        connection: &Connection,
        workspace: &str,
        session: Option<&str>,
        like: &str,
        cursor_updated: Option<i64>,
        cursor_id: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> ApiResult<FlowIndexPage> {
        let total: i64 = connection.query_row(
            "SELECT COUNT(*) FROM flow_search s JOIN entities e ON e.workspace_id=s.workspace_id AND e.id=s.flow_id \
             WHERE s.workspace_id=?1 AND (?2 IS NULL OR s.session_id=?2) AND s.content LIKE ?3 ESCAPE '\\'",
            params![workspace, session, like],
            |row| row.get(0),
        )?;
        let sql = format!(
            "SELECT {FLOW_INDEX_COLUMNS} FROM flow_search s \
             JOIN entities e ON e.workspace_id=s.workspace_id AND e.id=s.flow_id \
             WHERE s.workspace_id=?1 AND (?2 IS NULL OR s.session_id=?2) AND s.content LIKE ?3 ESCAPE '\\' \
             AND (?4 IS NULL OR e.updated_at < ?4 OR (e.updated_at = ?4 AND e.id > ?5)) \
             ORDER BY e.updated_at DESC, e.id LIMIT ?6 OFFSET ?7"
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement
            .query_map(
                params![
                    workspace,
                    session,
                    like,
                    cursor_updated,
                    cursor_id,
                    limit as i64 + 1,
                    offset as i64
                ],
                parse_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(finish_page(rows, total, limit))
    }
}

#[cfg(test)]
mod flow_index_tests {
    use super::*;

    fn insert_rows(db: &Database, workspace: &str, count: usize, tag: &str) -> Vec<String> {
        let mut ids = Vec::with_capacity(count);
        let mut connection = db.lock().unwrap();
        let tx = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        for index in 0..count {
            let id = uuid::Uuid::new_v4().to_string();
            let payload = serde_json::json!({
                "source": "native_capture",
                "type": if index % 25 == 0 { "paused" } else { "flow" },
                "sessionId": format!("00000000-0000-4000-8000-00000000000{}", index % 3),
                "method": if index % 2 == 0 { "GET" } else { "POST" },
                "url": format!("https://example.invalid/{tag}/items/{index}"),
                "status": if index % 7 == 0 { 500 } else { 200 },
                "startedAt": 1_700_000_000_000i64 + index as i64,
                "durationMs": index as f64 / 3.0,
                "responseBody": {"sha256": "0".repeat(64), "size": index as i64 * 2, "mimeType": "text/plain"},
                "app": "flow-index-test.exe",
                "protocol": "HTTP/1.1",
                "requestHeaders": [{"key": "x-test", "value": "not loaded"}]
            });
            let text = serde_json::to_string(&payload).unwrap();
            tx.execute(
                "INSERT INTO entities(workspace_id,id,kind,name,schema_version,revision,payload,updated_at) VALUES(?1,?2,'flow','Index fixture',1,1,?3,?4)",
                params![workspace, id, text, 1_700_000_000_000i64 + index as i64],
            )
            .unwrap();
            super::super::search::upsert_flow_search(&tx, workspace, &id, &payload).unwrap();
            ids.push(id);
        }
        tx.commit().unwrap();
        ids
    }

    #[test]
    fn flow_index_pages_ten_thousand_rows_without_payloads() {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::open(temp.path()).unwrap();
        let workspace = db.create_workspace("Index scale").unwrap();
        insert_rows(&db, &workspace.id, 10_500, "scale");

        let first = db
            .flow_index(FlowIndexInput {
                workspace_id: workspace.id.clone(),
                query: None,
                session_id: None,
                limit: 2000,
                offset: 0,
                cursor: None,
            })
            .unwrap();
        assert_eq!(first.total, 10_500);
        assert_eq!(first.rows.len(), 2000);
        assert!(matches!(first.rows[0].method.as_str(), "GET" | "POST"));
        assert!(first.rows[0].url.contains("/scale/items/"));
        assert_eq!(first.rows[0].app.as_deref(), Some("flow-index-test.exe"));
        assert!(first.rows[0].size_bytes.is_some());
        assert!(first.next_cursor.is_some());

        // Walk the whole index through cursors: every row is reachable and the
        // payload/header JSON is never returned by this command.
        let mut seen = first.rows.len();
        let mut cursor = first.next_cursor;
        let mut pages = 1;
        while let Some(next) = cursor {
            let page = db
                .flow_index(FlowIndexInput {
                    workspace_id: workspace.id.clone(),
                    query: None,
                    session_id: None,
                    limit: 2000,
                    offset: 0,
                    cursor: Some(next),
                })
                .unwrap();
            assert_eq!(page.total, 10_500);
            assert!(page.rows.len() <= 2000);
            seen += page.rows.len();
            cursor = page.next_cursor;
            pages += 1;
            assert!(pages <= 8, "cursor walk did not terminate");
        }
        assert_eq!(seen, 10_500);

        // Offset paging stays supported for the existing paged UI.
        let later = db
            .flow_index(FlowIndexInput {
                workspace_id: workspace.id.clone(),
                query: None,
                session_id: None,
                limit: 200,
                offset: 10_400,
                cursor: None,
            })
            .unwrap();
        assert_eq!(later.rows.len(), 100);
        assert_eq!(later.total, 10_500);
        assert!(later.next_cursor.is_none());

        let session = db
            .flow_index(FlowIndexInput {
                workspace_id: workspace.id.clone(),
                query: None,
                session_id: Some("00000000-0000-4000-8000-000000000001".into()),
                limit: 50,
                offset: 0,
                cursor: None,
            })
            .unwrap();
        assert_eq!(session.total, 3_500);
        assert!(session
            .rows
            .iter()
            .all(|row| row.session_id == "00000000-0000-4000-8000-000000000001"));
    }

    #[test]
    fn flow_index_search_and_session_filters_are_compact() {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::open(temp.path()).unwrap();
        let workspace = db.create_workspace("Index search").unwrap();
        insert_rows(&db, &workspace.id, 500, "needle");

        let hits = db
            .flow_index(FlowIndexInput {
                workspace_id: workspace.id.clone(),
                query: Some("items 499".into()),
                session_id: None,
                limit: 50,
                offset: 0,
                cursor: None,
            })
            .unwrap();
        assert_eq!(hits.total, 1);
        assert_eq!(hits.rows.len(), 1);
        assert!(hits.rows[0].url.ends_with("/needle/items/499"));
        assert_eq!(hits.rows[0].status, Some(200));

        let filtered = db
            .flow_index(FlowIndexInput {
                workspace_id: workspace.id.clone(),
                query: Some("needle".into()),
                session_id: Some("00000000-0000-4000-8000-000000000002".into()),
                limit: 500,
                offset: 0,
                cursor: None,
            })
            .unwrap();
        assert_eq!(filtered.total, filtered.rows.len() as i64);
        assert!(filtered
            .rows
            .iter()
            .all(|row| row.session_id == "00000000-0000-4000-8000-000000000002"));
        assert!(filtered.rows.iter().any(|row| row.kind == "paused"));

        let missing = db
            .flow_index(FlowIndexInput {
                workspace_id: workspace.id.clone(),
                query: Some("no-such-flow".into()),
                session_id: None,
                limit: 500,
                offset: 0,
                cursor: None,
            })
            .unwrap();
        assert_eq!(missing.total, 0);
        assert!(missing.rows.is_empty());
        assert!(missing.next_cursor.is_none());

        let bad_cursor = db.flow_index(FlowIndexInput {
            workspace_id: workspace.id,
            query: None,
            session_id: None,
            limit: 50,
            offset: 0,
            cursor: Some("not-a-cursor".into()),
        });
        assert!(bad_cursor.is_err());
    }
}
