use crate::{Format, RpcRequest, PARTIAL};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fmt,
    io::{self, Write},
};
use stratum_types::{
    bridge::{CliStatus, RolloutDigest},
    *,
};

// Unicode controls, format characters (including all bidi controls), and
// line/paragraph separators can change how a terminal displays unrelated text.
fn nonprinting(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}'
            | '\u{890}'..='\u{891}' | '\u{8e2}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}'
            | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}' | '\u{e0020}'..='\u{e007f}'
        )
}

pub struct Text<'a>(&'a str);

pub fn text(value: &str) -> Text<'_> {
    Text(value)
}

impl fmt::Display for Text<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut start = 0;
        for (i, c) in self.0.char_indices().filter(|&(_, c)| nonprinting(c)) {
            f.write_str(&self.0[start..i])?;
            // JSON escapes also work in pretty payloads, including keys and
            // supplementary characters encoded as a pair of surrogates.
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(f, "\\u{unit:04x}")?;
            }
            start = i + c.len_utf8();
        }
        f.write_str(&self.0[start..])
    }
}

// serde_json writes UTF-8 string fragments and escapes C0 inside strings.
// Keep its structural newlines and avoid buffering a second pretty payload.
struct PrettyOutput<'a>(&'a mut dyn Write);

impl Write for PrettyOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_ascii() && !buf.contains(&0x7f) {
            self.0.write_all(buf)?;
        } else {
            let fragment = std::str::from_utf8(buf).map_err(io::Error::other)?;
            write!(self.0, "{}", text(fragment))?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn line(out: &mut dyn Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    writeln!(out)
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> io::Result<T> {
    serde_json::from_slice(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

struct Printer<'a> {
    out: &'a mut dyn Write,
    format: Format,
}

impl Printer<'_> {
    fn one<T: Serialize>(
        &mut self,
        value: &T,
        table: impl FnOnce(&mut dyn Write, &T) -> io::Result<()>,
    ) -> io::Result<()> {
        match self.format {
            Format::Json | Format::Jsonl => line(self.out, value),
            Format::Table => table(self.out, value),
        }
    }

    fn rows<T: Serialize>(
        &mut self,
        page: &impl Serialize,
        rows: &[T],
        table: impl FnOnce(&mut dyn Write, &[T]) -> io::Result<()>,
    ) -> io::Result<()> {
        match self.format {
            Format::Json => line(self.out, page),
            Format::Jsonl => rows.iter().try_for_each(|v| line(self.out, v)),
            Format::Table => table(self.out, rows),
        }
    }
}

fn sessions(out: &mut dyn Write, rows: &[SessionSummary]) -> io::Result<()> {
    writeln!(out, "SESSION\tSTATUS\tSTEPS\tERRORS\tTITLE")?;
    for s in rows {
        writeln!(
            out,
            "{}\t{:?}\t{}\t{}\t{}",
            text(&s.id),
            s.status,
            s.step_count,
            s.error_count,
            text(&s.title)
        )?;
    }
    Ok(())
}

fn events(out: &mut dyn Write, rows: &[TrajectoryEvent]) -> io::Result<()> {
    writeln!(out, "INDEX\tTURN\tKIND\tPREVIEW")?;
    for e in rows {
        let (kind, content) = match &e.kind {
            EventKind::UserPrompt { content } => ("user_prompt", content),
            EventKind::Reasoning { content, .. } => ("reasoning", content),
            EventKind::AssistantOutput { content } => ("assistant_output", content),
            EventKind::ToolCall {
                arguments_preview,
                tool_name,
                ..
            } => (tool_name.as_str(), arguments_preview),
            EventKind::ToolResult { output_preview, .. } => ("tool_result", output_preview),
            EventKind::SubagentSpawn { link } => ("subagent_spawn", &link.child_session_id),
            EventKind::SystemOrState { detail, .. } => ("system_or_state", detail),
        };
        writeln!(
            out,
            "{}\t{}\t{}\t{}",
            e.index,
            e.turn_index,
            text(kind),
            text(content)
        )?;
    }
    Ok(())
}

fn analysis(
    out: &mut dyn Write,
    summary: &SessionSummary,
    insights: &TrajectoryInsights,
) -> io::Result<()> {
    writeln!(out, "{}  {}", text(&summary.id), text(&summary.title))?;
    writeln!(out, "{}", text(&insights.digest))?;
    for warning in &insights.anomalies {
        writeln!(
            out,
            "Event {}  {}",
            warning.event_index,
            text(&warning.description)
        )?;
    }
    for peer in &insights.similar_sessions {
        writeln!(
            out,
            "Similar  {:.3}  {}",
            peer.score,
            text(&peer.session_id)
        )?;
    }
    Ok(())
}

fn errors(out: &mut dyn Write, messages: &[String]) -> io::Result<()> {
    for msg in messages {
        writeln!(out, "Error  {}", text(msg))?;
    }
    Ok(())
}

pub fn render(
    out: &mut dyn Write,
    format: Format,
    request: &RpcRequest,
    body: &[u8],
) -> io::Result<u8> {
    use RpcRequest::*;
    let mut printer = Printer { out, format };
    let mut partial = false;
    match request {
        Status => printer.one(&decode::<CliStatus>(body)?, |out, s| {
            writeln!(
                out,
                "CLI mode  {}  v{}  {}",
                if s.running { "running" } else { "stopped" },
                s.protocol_version,
                s.endpoint.map(|e| e.to_string()).unwrap_or_default()
            )
        })?,
        Sync { .. } => {
            let report: SyncReport = decode(body)?;
            partial = !report.errors.is_empty();
            printer.one(&report, |out, r| {
                writeln!(
                    out,
                    "Scanned {}  Updated {}  Skipped {}",
                    r.scanned, r.updated, r.skipped
                )?;
                if r.too_large > 0 {
                    writeln!(out, "Too large {}", r.too_large)?;
                }
                errors(out, &r.errors)
            })?;
        }
        ListSessions { .. } => {
            let page: SessionListResponse = decode(body)?;
            printer.rows(&page, &page.sessions, |out, rows| {
                sessions(out, rows)?;
                writeln!(out, "{} of {} sessions", rows.len(), page.total)
            })?;
        }
        ListProjects { .. } => {
            let projects: Vec<ProjectSummary> = decode(body)?;
            printer.rows(&projects, &projects, |out, rows| {
                writeln!(out, "SESSIONS\tWITH ERRORS\tPROJECT")?;
                for row in rows {
                    writeln!(
                        out,
                        "{}\t{}\t{}",
                        row.session_count,
                        row.error_session_count,
                        text(&row.cwd)
                    )?;
                }
                Ok(())
            })?;
        }
        SearchGlobal { .. } => {
            let hits: Vec<SearchHit> = decode(body)?;
            printer.rows(&hits, &hits, |out, rows| {
                writeln!(out, "SESSION\tEVENT\tSNIPPET")?;
                for hit in rows {
                    writeln!(
                        out,
                        "{}\t{}\t{}",
                        text(&hit.session_id),
                        hit.event_index,
                        text(&hit.snippet)
                    )?;
                }
                Ok(())
            })?;
        }
        GetSessionDetail { .. } => {
            printer.one(&decode::<SessionDetail>(body)?, |out, detail| {
                analysis(out, &detail.summary, &detail.insights)?;
                events(out, &detail.events)
            })?
        }
        GetSessionEvents { .. } => {
            let page: SessionEventPage = decode(body)?;
            printer.rows(&page, &page.events, |out, rows| {
                events(out, rows)?;
                writeln!(out, "{} of {} events", rows.len(), page.total)
            })?;
        }
        GetEventFullPayload { .. } => {
            printer.one(&decode::<EventFullPayload>(body)?, |out, payload| {
                serde_json::to_writer_pretty(PrettyOutput(out), payload)?;
                writeln!(out)
            })?
        }
        GetLineageTree { .. } => printer.one(&decode::<LineageTree>(body)?, |out, graph| {
            writeln!(out, "Root  {}", text(&graph.root_session_id))?;
            sessions(out, &graph.sessions)?;
            for e in &graph.edges {
                writeln!(
                    out,
                    "{} -> {}  {:?}  {:.2}",
                    text(&e.parent_session_id),
                    text(&e.child_session_id),
                    e.relation,
                    e.confidence
                )?;
            }
            Ok(())
        })?,
        GetRolloutAnalysis { .. } => printer
            .one(&decode::<RolloutAnalysis>(body)?, |out, value| {
                analysis(out, &value.summary, &value.insights)
            })?,
        GetRolloutDigest { .. } => printer.one(&decode::<RolloutDigest>(body)?, |out, value| {
            writeln!(out, "{}", text(&value.digest))
        })?,
        GetCohortAnalytics { .. } => {
            printer.one(&decode::<CohortAnalytics>(body)?, |out, cohort| {
                writeln!(
                    out,
                    "{} sessions  {} clusters",
                    cohort.session_count,
                    cohort.clusters.len()
                )?;
                if let Some(rate) = cohort.pass_rate {
                    writeln!(out, "Pass rate  {:.1}%", rate * 100.)?;
                }
                writeln!(out, "SESSIONS\tMODEL")?;
                for (model, count) in &cohort.model_counts {
                    writeln!(out, "{count}\t{}", text(model))?;
                }
                Ok(())
            })?
        }
        ImportDataset { .. } => {
            let report: ImportReport = decode(body)?;
            partial = !report.errors.is_empty();
            printer.one(&report, |out, r| {
                writeln!(
                    out,
                    "Imported {} into {}",
                    r.imported,
                    text(&r.dataset_name)
                )?;
                errors(out, &r.errors)
            })?;
        }
        ExportDataset { .. } => printer.one(&decode::<ExportReport>(body)?, |out, report| {
            writeln!(
                out,
                "Exported {} to {}",
                report.exported,
                text(&report.output_path)
            )
        })?,
    }
    Ok(if partial { PARTIAL } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const VISIBLE: &str = "検証 日本語 한글 हिन्दी café e\u{301} مرحبا 🌏";
    const CONTROLS: &str = "\0\t\n\r\x1b[31m\x7f\u{85}\u{9b}\u{61c}\u{200b}\u{200e}\u{200f}\u{2028}\u{2029}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}\u{feff}\u{e0001}";

    fn rendered(format: Format, request: &RpcRequest, response: &impl Serialize) -> String {
        let mut output = Vec::new();
        render(
            &mut output,
            format,
            request,
            &serde_json::to_vec(response).unwrap(),
        )
        .unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn table_fields_and_diagnostics_escape_terminal_controls() {
        let input = format!("{VISIBLE}{CONTROLS}");
        let field = text(&input).to_string();
        assert!(field.starts_with(VISIBLE));
        assert!(field.contains(r"\u001b[31m\u007f\u0085\u009b"));
        for c in CONTROLS.chars().filter(|c| !c.is_ascii_graphic()) {
            assert!(!field.contains(c), "unescaped U+{:04X}", c as u32);
        }
        let request = RpcRequest::SearchGlobal {
            query: "test".into(),
            filter: SessionFilter::default(),
        };
        let hits = [SearchHit {
            session_id: input.clone(),
            event_index: 1,
            title: String::new(),
            harness: HarnessKind::Codex,
            snippet: input.clone(),
        }];
        let table = rendered(Format::Table, &request, &hits);
        assert_eq!(
            table,
            format!("SESSION\tEVENT\tSNIPPET\n{field}\t1\t{field}\n")
        );
        for format in [Format::Json, Format::Jsonl] {
            let output = rendered(format, &request, &hits);
            let value: serde_json::Value = serde_json::from_str(&output).unwrap();
            let hit = if format == Format::Json {
                &value[0]
            } else {
                &value
            };
            assert_eq!(hit["session_id"], input);
            assert_eq!(hit["snippet"], input);
        }
    }

    #[test]
    fn pretty_payload_escapes_nested_keys_and_values_and_remains_valid_json() {
        let request = RpcRequest::GetEventFullPayload {
            session_id: "id".into(),
            event_index: 3,
        };
        let payload = EventFullPayload {
            session_id: "id".into(),
            event_index: 3,
            output: Some(format!("{VISIBLE}{CONTROLS}")),
            arguments: Some("ASCII\x7f".into()),
            raw: Some(json!({ (CONTROLS): [VISIBLE, CONTROLS, "\\u202e"] })),
            ..Default::default()
        };
        for format in [Format::Table, Format::Json, Format::Jsonl] {
            let output = rendered(format, &request, &payload);
            assert_eq!(
                serde_json::from_str::<EventFullPayload>(&output).unwrap(),
                payload
            );
            if format == Format::Table {
                assert!(output.contains("\n  \"raw\": {"));
                assert!(output.contains(VISIBLE));
                assert!(output.contains(r"ASCII\u007f"));
                assert!(output.contains(r"\u202e\u2066"));
                assert!(output.chars().all(|c| c == '\n' || !nonprinting(c)));
            }
        }
    }
}
