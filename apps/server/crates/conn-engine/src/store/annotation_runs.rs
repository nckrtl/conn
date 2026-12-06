//! Lookups across threads for annotation runs (`crate::annotation_runs`). Each reads the
//! `queued_annotation_runs` partial index, so the cost follows the queued annotation runs, not
//! the threads.

use rusqlite::{Connection, params};
use serde_json::Value;

use super::{StoreRead, StoreResult, Tx, err, parse};

const QUEUED: &str = "kind = 'runs' AND json_valid(body)
     AND json_extract(body, '$.kind') = 'annotation'
     AND json_extract(body, '$.status') = 'queued'";

/// Threads with a queued annotation run of `project_id`.
fn threads(conn: &Connection, project_id: &str) -> StoreResult<Vec<String>> {
    let sql = format!(
        "SELECT DISTINCT thread_id FROM entities WHERE {QUEUED}
         AND json_extract(body, '$.annotationProjectId') = ?1 ORDER BY thread_id"
    );
    let mut stmt = conn.prepare_cached(&sql).map_err(err)?;
    let rows = stmt
        .query_map([project_id], |row| row.get::<_, String>(0))
        .map_err(err)?;
    rows.collect::<Result<_, _>>().map_err(err)
}

/// Annotation ids of `project_id` that a queued annotation run of any thread holds.
fn queued_ids(conn: &Connection, project_id: &str) -> StoreResult<Vec<String>> {
    let sql = format!(
        "SELECT body FROM entities WHERE {QUEUED}
         AND json_extract(body, '$.annotationProjectId') = ?1"
    );
    let mut stmt = conn.prepare_cached(&sql).map_err(err)?;
    let bodies = stmt
        .query_map([project_id], |row| row.get::<_, String>(0))
        .map_err(err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;
    let mut ids = Vec::new();
    for body in bodies {
        let run: Value = parse(body)?;
        ids.extend(
            run["annotationIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str().map(str::to_owned)),
        );
    }
    Ok(ids)
}

impl StoreRead<'_> {
    pub(crate) fn annotation_run_threads(&self, project_id: &str) -> StoreResult<Vec<String>> {
        threads(self.conn, project_id)
    }

    /// Projects with a queued annotation run on any thread.
    pub(crate) fn annotation_run_projects(&self) -> StoreResult<Vec<String>> {
        let sql = format!(
            "SELECT DISTINCT json_extract(body, '$.annotationProjectId') FROM entities
             WHERE {QUEUED} AND json_type(body, '$.annotationProjectId') = 'text'"
        );
        let mut stmt = self.conn.prepare_cached(&sql).map_err(err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(err)?;
        rows.collect::<Result<_, _>>().map_err(err)
    }

    /// The runs `command_id` created, in creation order (`created_runs_by_command`), each with
    /// the annotation it was queued for.
    pub(crate) fn created_annotation_runs(
        &self,
        command_id: &str,
    ) -> StoreResult<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT json_extract(event, '$.payload.id'),
                        json_extract(event, '$.payload.annotationIds[0]') FROM events
                 WHERE command_id = ?1 AND type = 'run.created' ORDER BY seq",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![command_id], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })
            .map_err(err)?;
        let runs: Vec<(Option<String>, Option<String>)> =
            rows.collect::<Result<_, _>>().map_err(err)?;
        Ok(runs
            .into_iter()
            .filter_map(|(run, annotation)| Some((run?, annotation?)))
            .collect())
    }
}

impl Tx<'_> {
    pub(crate) fn queued_annotation_ids(&self, project_id: &str) -> StoreResult<Vec<String>> {
        queued_ids(&self.tx, project_id)
    }
}
