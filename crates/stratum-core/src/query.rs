use crate::{profiles, search::SearchTerms, Store};
use anyhow::Result;
use rusqlite::{params, params_from_iter, types::Value, OptionalExtension, Row};
use serde::de::DeserializeOwned;
use stratum_analytics::Engine;
use stratum_types::*;

fn filters(filter: &SessionFilter) -> Result<(String, Vec<Value>)> {
    let mut sql = String::from(" WHERE 1");
    let mut args = Vec::new();
    if !filter.harnesses.is_empty() {
        sql.push_str(" AND s.harness IN (SELECT value FROM json_each(?))");
        args.push(serde_json::to_string(&filter.harnesses)?.into());
    }
    if let Some(source) = filter.source_kind {
        sql.push_str(" AND s.source_kind = json_extract(?, '$')");
        args.push(serde_json::to_string(&source)?.into());
    }
    if let Some(name) = &filter.dataset_name {
        sql.push_str(" AND s.dataset_name = ?");
        args.push(name.clone().into());
    }
    if let Some(model) = &filter.model {
        sql.push_str(" AND s.model = ?");
        args.push(model.clone().into());
    }
    if let Some(project) = &filter.project {
        sql.push_str(" AND s.cwd = ?");
        args.push(project_key(project).into());
    }
    if let Some(status) = filter.status {
        sql.push_str(" AND s.status = json_extract(?, '$')");
        args.push(serde_json::to_string(&status)?.into());
    }
    if filter.only_roots {
        sql.push_str(
            " AND s.parent_id IS NULL AND s.id NOT IN
             (SELECT child_id FROM edges UNION ALL SELECT child_id FROM invocations INDEXED BY by_child WHERE child_id IS NOT NULL)",
        );
    }
    if let Some(flag) = filter.has_errors {
        sql.push_str(" AND (s.error_count > 0) = ?");
        args.push(flag.into());
    }
    if let Some(flag) = filter.has_subagents {
        // Include inferred links and children whose parent has no explicit spawn event.
        sql.push_str(if flag {
            " AND s.id IN "
        } else {
            " AND s.id NOT IN "
        });
        sql.push_str(
            "(SELECT id FROM sessions WHERE subagent_count > 0
              UNION ALL SELECT parent_id FROM sessions INDEXED BY by_parent WHERE parent_id IS NOT NULL
              UNION ALL SELECT parent_id FROM edges
              UNION ALL SELECT parent_id FROM invocations WHERE edge IS NOT NULL)",
        );
    }
    Ok((sql, args))
}

pub(crate) fn decode<T: DeserializeOwned>(row: &Row<'_>, column: usize) -> rusqlite::Result<T> {
    serde_json::from_slice(row.get_ref(column)?.as_bytes()?).map_err(|err| {
        // Serde may quote the entire stored value in an unknown-variant
        // diagnostic. Retain the location without putting that data in the
        // SQLite error or its source chain.
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            format!(
                "invalid index JSON at line {}, column {}",
                err.line(),
                err.column()
            )
            .into(),
        )
    })
}

fn session_filters(filter: &SessionFilter) -> Result<(String, Vec<Value>)> {
    let (mut sql, mut args) = filters(filter)?;
    if let Some(query) = filter.query.as_deref().filter(|q| !q.trim().is_empty()) {
        let predicate = SearchTerms::parse(query)?.predicate(&mut args);
        sql.push_str(&format!(
            " AND s.id IN (SELECT session_id FROM search WHERE {predicate})"
        ));
    }
    Ok((sql, args))
}

impl Store {
    pub fn list_projects(&self, filter: &SessionFilter) -> Result<Vec<ProjectSummary>> {
        let mut filter = filter.clone();
        filter.project = None;
        let (sql, args) = session_filters(&filter)?;
        let mut stmt = self.db.prepare(&format!(
            "SELECT cwd, count(*), sum(error_count > 0), max(started_at_ms) AS latest
             FROM sessions s INDEXED BY by_project {sql}
             GROUP BY cwd ORDER BY latest DESC, cwd"
        ))?;
        let projects = stmt
            .query_map(params_from_iter(args), |row| {
                let cwd: String = row.get(0)?;
                let (name, parent_hint) = match cwd.rsplit_once('/') {
                    Some((parent, name)) if !name.is_empty() => {
                        let parent = if parent.is_empty()
                            || (parent.len() == 2
                                && parent.ends_with(':')
                                && parent.as_bytes()[0].is_ascii_alphabetic())
                        {
                            &cwd[..parent.len() + 1]
                        } else {
                            parent
                        };
                        (name.to_owned(), Some(parent.to_owned()))
                    }
                    _ => (cwd.clone(), None),
                };
                Ok(ProjectSummary {
                    cwd,
                    name,
                    parent_hint,
                    session_count: row.get(1)?,
                    error_session_count: row.get(2)?,
                    latest_started_at_ms: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(projects)
    }

    pub fn list_sessions(&self, filter: &SessionFilter) -> Result<SessionListResponse> {
        let (sql, mut args) = session_filters(filter)?;
        let order = match filter.sort_by {
            SessionSort::StartedAtMs => "s.started_at_ms DESC",
            SessionSort::DurationMs => "s.duration_ms DESC",
            SessionSort::StepCount => "s.step_count DESC",
            SessionSort::ErrorCount => "s.error_count DESC",
            SessionSort::Title => "s.title COLLATE NOCASE",
        };
        // A single predicate can seek its own index. For combined conditions,
        // stay on a covering index instead of decoding summary for residual filters.
        let source = if filter.project.is_some() {
            "sessions s INDEXED BY by_project"
        } else if filter.only_roots || args.len() > 1 {
            "sessions s INDEXED BY by_time"
        } else {
            "sessions s"
        };
        let select =
            format!("SELECT summary FROM {source} {sql} ORDER BY {order},s.id LIMIT ? OFFSET ?");
        let total = self.db.query_row(
            &format!("SELECT count(*) FROM {source} {sql}"),
            params_from_iter(&args),
            |row| row.get(0),
        )?;
        args.push(filter.limit.unwrap_or(100).min(1000).into());
        args.push(filter.offset.unwrap_or(0).into());
        let sessions = self
            .db
            .prepare(&select)?
            .query_map(params_from_iter(&args), |row| decode(row, 0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(SessionListResponse { sessions, total })
    }

    /// Find events containing every whitespace-separated literal in one body.
    /// Like the session query filter, this searches substrings, so `cat` matches
    /// `scat` and `concatenation`. Only the session filter includes metadata.
    pub fn search_global(
        &self,
        query: &str,
        filter: &SessionFilter,
        limit: Option<u32>,
    ) -> Result<Vec<SearchHit>> {
        let Some(first_word) = query.split_whitespace().next() else {
            return Ok(vec![]);
        };
        let terms = SearchTerms::parse(query)?;
        let mut args = Vec::new();
        let snippet = terms.snippet_sql(&mut args);
        let (sql, filter_args) = filters(filter)?;
        args.extend(filter_args);
        let predicate = terms.predicate(&mut args);
        let order = terms.order();
        args.push(limit.or(filter.limit).unwrap_or(50).min(500).into());
        args.push(filter.offset.unwrap_or(0).into());
        let mut stmt = self.db.prepare(&format!(
            "SELECT s.id,search.event_index,s.title,json_quote(s.harness),
             CASE WHEN instr(search.body, char(0)) = 0 THEN {snippet} END,search.rowid
             FROM search JOIN sessions s ON s.id=search.session_id {sql}
             AND search.rowid > 0 AND {predicate} ORDER BY {order} LIMIT ? OFFSET ?"
        ))?;
        let hits = stmt
            .query_map(params_from_iter(&args), |row| {
                Ok(SearchHit {
                    session_id: row.get(0)?,
                    event_index: row.get(1)?,
                    title: row.get(2)?,
                    harness: decode(row, 3)?,
                    snippet: match row.get(4)? {
                        Some(snippet) => snippet,
                        None => terms.nul_snippet(&self.db, row.get(5)?, first_word)?,
                    },
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(hits)
    }

    fn summary(&self, id: &str) -> Result<SessionSummary> {
        Ok(self
            .db
            .query_row("SELECT summary FROM sessions WHERE id=?", [id], |row| {
                decode(row, 0)
            })?)
    }

    /// Offset counts rows, even if an imported session has gaps in event indices.
    /// An unknown session is distinct from a known session with an empty page.
    pub fn get_session_events(
        &self,
        id: &str,
        limit: u32,
        offset: u32,
    ) -> Result<SessionEventPage> {
        let total = self.db.query_row(
            "SELECT (SELECT count(*) FROM events WHERE session_id=s.id) FROM sessions s WHERE id=?",
            [id],
            |row| row.get(0),
        )?;
        let mut stmt = self.db.prepare(
            "SELECT preview FROM events WHERE session_id=? ORDER BY event_index LIMIT ? OFFSET ?",
        )?;
        let events = stmt
            .query_map(params![id, limit.min(1000), offset], |row| decode(row, 0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(SessionEventPage { events, total })
    }

    pub fn get_event_full_payload(&self, id: &str, index: u32) -> Result<EventFullPayload> {
        Ok(self.db.query_row(
            "SELECT p.payload,e.preview FROM events e LEFT JOIN payloads p ON e.pk=p.event_pk
             WHERE e.session_id=? AND e.event_index=?",
            params![id, index],
            |row| {
                let mut payload: EventFullPayload =
                    if matches!(row.get_ref(0)?, rusqlite::types::ValueRef::Null) {
                        EventFullPayload {
                            session_id: id.into(),
                            event_index: index,
                            ..Default::default()
                        }
                    } else {
                        decode(row, 0)?
                    };
                // Short tool fields live only in the preview. Preserve the IPC
                // response shape for both migrated and newly indexed events.
                let preview: serde_json::Value = decode(row, 1)?;
                let field = |key: &str| preview[key].as_str().map(str::to_owned);
                payload.output = payload.output.or_else(|| field("output_preview"));
                payload.arguments = payload.arguments.or_else(|| field("arguments_preview"));
                payload.diff = payload.diff.or_else(|| field("diff_preview"));
                payload.raw.get_or_insert(preview);
                Ok(payload)
            },
        )?)
    }

    pub fn get_lineage_tree(&self, id: &str) -> Result<LineageTree> {
        // UNION deduplicates visited nodes, even for cyclic or conflicting input.
        let mut stmt = self.db.prepare(
            "WITH RECURSIVE family(id) AS (
                SELECT ?
                UNION SELECT s.id FROM sessions s JOIN family f ON s.parent_id=f.id
                UNION SELECT s.parent_id FROM sessions s JOIN family f ON s.id=f.id WHERE s.parent_id IS NOT NULL
                UNION SELECT child_id FROM lineage JOIN family f ON parent_id=f.id
                UNION SELECT parent_id FROM lineage JOIN family f ON child_id=f.id
             ) SELECT s.summary FROM sessions s JOIN family f ON s.id=f.id ORDER BY s.started_at_ms,s.id")?;
        let sessions = stmt
            .query_map([id], |row| decode(row, 0))?
            .collect::<rusqlite::Result<Vec<SessionSummary>>>()?;
        anyhow::ensure!(sessions.iter().any(|s| s.id == id), "unknown session {id}");
        let ids = sessions.iter().map(|s| &s.id).collect::<Vec<_>>();
        let mut stmt = self.db.prepare(
            "SELECT edge FROM (
                SELECT edge,parent_id,child_id,row_number() OVER (
                    PARTITION BY parent_id,child_id ORDER BY edge ->> 'confidence' DESC,owner
                ) AS priority FROM lineage WHERE parent_id IN (SELECT value FROM json_each(?))
             ) WHERE priority=1 ORDER BY parent_id,child_id",
        )?;
        let edges = stmt
            .query_map([serde_json::to_string(&ids)?], |row| decode(row, 0))?
            .collect::<rusqlite::Result<Vec<LineageEdge>>>()?;
        let root_session_id = sessions
            .iter()
            .find(|s| {
                !s.parent_session_id
                    .as_ref()
                    .is_some_and(|parent| ids.contains(&parent))
                    && !edges.iter().any(|edge| edge.child_session_id == s.id)
            })
            .unwrap_or(&sessions[0])
            .id
            .clone();
        Ok(LineageGraph {
            root_session_id,
            sessions,
            edges,
        })
    }

    fn recent_trajectories(
        &self,
        predicate: &str,
        mut args: Vec<Value>,
        limit: usize,
    ) -> Result<Vec<Trajectory>> {
        args.push((limit as i64).into());
        let mut stmt = self.db.prepare(&format!(
            "SELECT summary FROM sessions s {predicate} ORDER BY s.started_at_ms DESC, s.id LIMIT ?"
        ))?;
        let mut rows = stmt.query(params_from_iter(args))?;
        let mut trajectories = Vec::new();
        while let Some(row) = rows.next()? {
            let summary: SessionSummary = decode(row, 0)?;
            trajectories.push(Trajectory {
                events: profiles::events(&self.db, &summary.id)?,
                summary,
            });
        }
        Ok(trajectories)
    }

    fn recent_profiles(
        &self,
        predicate: &str,
        mut args: Vec<Value>,
        limit: usize,
    ) -> Result<Vec<SessionProfile>> {
        args.push((limit as i64).into());
        let mut stmt = self.db.prepare(&format!(
            "SELECT s.id,a.profile FROM sessions s
             LEFT JOIN session_analytics a ON a.session_pk=s.pk
             {predicate} ORDER BY s.started_at_ms DESC, s.id LIMIT ?"
        ))?;
        let mut rows = stmt.query(params_from_iter(args))?;
        let mut sample = Vec::new();
        while let Some(row) = rows.next()? {
            if matches!(row.get_ref(1)?, rusqlite::types::ValueRef::Null) {
                let id = row.get_ref(0)?.as_str()?;
                sample.push(
                    Engine
                        .precompute(&self.summary(id)?, &profiles::events(&self.db, id)?)
                        .1,
                );
            } else {
                sample.push(decode(row, 1)?);
            }
        }
        Ok(sample)
    }

    fn profile_insights(
        &self,
        summary: &SessionSummary,
        previews: Option<&[TrajectoryEvent]>,
    ) -> Result<TrajectoryInsights> {
        let cached = self
            .db
            .query_row(
                "SELECT a.insights,a.profile FROM sessions s
                 JOIN session_analytics a ON a.session_pk=s.pk WHERE s.id=? AND a.profile IS NOT NULL",
                [&summary.id],
                |row| Ok((decode(row, 0)?, decode(row, 1)?)),
            )
            .optional()?;
        let (mut insights, target) = match cached {
            Some(pair) => pair,
            // An upgraded index can be read before profile backfill finishes.
            None => match previews {
                Some(events) => Engine.precompute(summary, events),
                None => Engine.precompute(summary, &profiles::events(&self.db, &summary.id)?),
            },
        };
        let candidates =
            self.recent_profiles("WHERE s.id <> ?", vec![summary.id.clone().into()], 150)?;
        insights.similar_sessions = Engine.similar_profiles(&target, &candidates, 5);
        Ok(insights)
    }

    pub fn get_rollout_analysis(&self, id: &str) -> Result<RolloutAnalysis> {
        let summary = self.summary(id)?;
        Ok(RolloutAnalysis {
            insights: self.profile_insights(&summary, None)?,
            lineage: self.get_lineage_tree(id)?,
            summary,
        })
    }

    pub fn get_session_detail(&self, id: &str, analytics: &dyn Analytics) -> Result<SessionDetail> {
        let trajectory = Trajectory {
            summary: self.summary(id)?,
            events: profiles::events(&self.db, id)?,
        };
        let insights = if analytics.supports_profiles() {
            self.profile_insights(&trajectory.summary, Some(&trajectory.events))?
        } else {
            let candidates =
                self.recent_trajectories("WHERE s.id <> ?", vec![id.to_owned().into()], 150)?;
            analytics.analyze_in_cohort(&trajectory, &candidates)
        };
        Ok(SessionDetail {
            summary: trajectory.summary,
            events: trajectory.events,
            lineage: self.get_lineage_tree(id)?,
            insights,
        })
    }

    pub fn cohort(
        &self,
        filter: &SessionFilter,
        analytics: &dyn Analytics,
    ) -> Result<CohortAnalytics> {
        let (sql, args) = session_filters(filter)?;
        let (mut result, sampled) = if analytics.supports_profiles() {
            let sample = self.recent_profiles(&sql, args.clone(), COHORT_SAMPLE_LIMIT)?;
            (Engine.cohort_profiles(&sample), sample.len())
        } else {
            let sample = self.recent_trajectories(&sql, args.clone(), COHORT_SAMPLE_LIMIT)?;
            (analytics.cohort(&sample), sample.len())
        };
        if sampled < COHORT_SAMPLE_LIMIT {
            return Ok(result);
        }
        // Stream only summary fields across the full selection. Pagination and
        // list sort order must never change the sample or the denominators.
        let mut stmt = self.db.prepare(&format!(
            "SELECT model, summary ->> 'reward', summary ->> 'resolved'
             FROM sessions s {sql} ORDER BY s.started_at_ms DESC, s.id"
        ))?;
        let mut rows = stmt.query(params_from_iter(args))?;
        result.session_count = 0;
        result.model_counts.clear();
        result.rewards.clear();
        let (mut passed, mut judged) = (0_u64, 0_u64);
        while let Some(row) = rows.next()? {
            result.session_count += 1;
            if let Some(model) = row.get::<_, Option<String>>(0)? {
                let model = model.trim();
                if !model.is_empty() {
                    *result.model_counts.entry(model.into()).or_default() += 1;
                }
            }
            if let Some(reward) = row.get::<_, Option<f64>>(1)? {
                result.rewards.push(reward);
            }
            if let Some(resolved) = row.get::<_, Option<bool>>(2)? {
                judged += 1;
                passed += u64::from(resolved);
            }
        }
        result.pass_rate = if judged > 0 {
            Some(passed as f64 / judged as f64)
        } else {
            None
        };
        Ok(result)
    }

    pub fn session_for_export(&self, id: &str) -> Result<ParsedSession> {
        load_session(&self.db, self.summary(id)?)
    }
}

pub(super) fn load_session(
    db: &rusqlite::Connection,
    summary: SessionSummary,
) -> Result<ParsedSession> {
    let id = &summary.id;
    let events = profiles::events(db, id)?;
    let payloads = db
        .prepare(
            "SELECT p.payload FROM events e JOIN payloads p ON p.event_pk=e.pk
             WHERE e.session_id=? ORDER BY e.event_index",
        )?
        .query_map([id], |row| decode(row, 0))?
        .collect::<rusqlite::Result<_>>()?;
    let edges = db
        .prepare("SELECT edge FROM lineage WHERE owner=?")?
        .query_map([id], |row| decode(row, 0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ParsedSession {
        summary,
        events,
        payloads,
        edges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_enum_is_absent_from_sqlite_conversion_errors() -> Result<()> {
        let mut store = Store::open(":memory:")?;
        let session = ParsedSession::new(SessionSummary::new(HarnessKind::Codex, "test", "test"));
        store.upsert_sessions(&[session])?;
        let invalid = format!("private-enum-\x1b\u{202e}{}", "界".repeat(100_000));
        store.db.execute(
            "UPDATE sessions SET summary=json_set(summary, '$.harness', ?)",
            [&invalid],
        )?;
        let err = store.list_sessions(&SessionFilter::default()).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::FromSqlConversionFailure(..))
        ));
        let message = format!("{err:#}");
        assert!(message.contains("invalid index JSON"));
        assert!(message.len() < 256);
        assert!(!message.contains("private-enum"));
        Ok(())
    }

    #[test]
    fn metadata_filters_sessions_but_only_events_produce_hits() -> Result<()> {
        let mut store = Store::open(":memory:")?;
        let mut empty = ParsedSession::new(SessionSummary::new(
            HarnessKind::Codex,
            "empty",
            "empty.jsonl",
        ));
        empty.summary.title = "Metadata shared".into();
        let mut populated = ParsedSession::new(SessionSummary::new(
            HarnessKind::Codex,
            "populated",
            "populated.jsonl",
        ));
        populated.summary.title = "Metadata shared".into();
        populated.events.push(TrajectoryEvent {
            id: "e0".into(),
            index: 0,
            turn_index: 0,
            timestamp_ms: None,
            duration_ms: None,
            kind: EventKind::UserPrompt {
                content: "shared prompt".into(),
            },
        });
        store.upsert_sessions(&[empty, populated])?;

        let filter = SessionFilter {
            query: Some("metadata".into()),
            ..Default::default()
        };
        assert_eq!(store.list_sessions(&filter)?.total, 2);
        assert!(store.search_global("metadata", &filter, None)?.is_empty());
        let hits = store.search_global("shared", &filter, None)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "codex:populated");
        assert_eq!(hits[0].event_index, 0);
        assert!(hits[0].snippet.contains("shared prompt"));
        Ok(())
    }

    #[test]
    fn large_cohort_samples_recent_events_but_counts_every_filtered_summary() -> Result<()> {
        let mut store = Store::open(":memory:")?;
        let mut summary = SessionSummary::new(HarnessKind::Codex, "seed", "sample.jsonl");
        summary.title = "identical short task".into();
        // Seed summaries directly so this test measures the read path, not ingestion.
        store.db.execute(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i < 13001)
             INSERT INTO sessions(id,summary)
             SELECT 'codex:' || i, json_set(?1,
                '$.id', 'codex:' || i,
                '$.started_at_ms', i,
                '$.model', CASE WHEN i=1 THEN 'old' ELSE 'recent' END,
                '$.token_usage.input_tokens', i,
                '$.reward', CASE WHEN i=1 THEN 0.5 ELSE NULL END,
                '$.resolved', json(CASE WHEN i=1 THEN 'true' WHEN i=13001 THEN 'false' ELSE 'null' END))
             FROM seq", [serde_json::to_string(&summary)?])?;
        store.upsert_sessions(&[ParsedSession::new(SessionSummary::new(
            HarnessKind::Pi,
            "excluded",
            "other",
        ))])?;
        let c = store.cohort(
            &SessionFilter {
                harnesses: vec![HarnessKind::Codex],
                sort_by: SessionSort::Title,
                limit: Some(1),
                offset: Some(2),
                ..Default::default()
            },
            &stratum_analytics::Engine,
        )?;
        assert_eq!(c.session_count, 13_001);
        assert_eq!(c.model_counts["old"], 1);
        assert_eq!(c.model_counts["recent"], 13_000);
        assert_eq!(c.pass_rate, Some(0.5));
        assert_eq!(c.rewards, [0.5]);
        assert_eq!(c.token_counts.len(), COHORT_SAMPLE_LIMIT);
        assert_eq!(c.token_counts.first(), Some(&13_001));
        assert_eq!(c.token_counts.last(), Some(&12_002));
        assert_eq!(c.clusters[0].session_ids.len(), COHORT_SAMPLE_LIMIT);
        Ok(())
    }
}
