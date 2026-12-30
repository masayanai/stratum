use anyhow::Result;
use stratum_core::Store;
use stratum_types::*;

fn session(name: &str, bodies: &[&str]) -> ParsedSession {
    let mut session =
        ParsedSession::new(SessionSummary::new(HarnessKind::Codex, name, "test.jsonl"));
    for (index, body) in bodies.iter().enumerate() {
        session.events.push(TrajectoryEvent {
            id: format!("e{index}"),
            index: index as u32,
            turn_index: 0,
            timestamp_ms: None,
            duration_ms: None,
            kind: EventKind::UserPrompt {
                content: (*body).into(),
            },
        });
    }
    session
}

// Compare the same query across both APIs for event-only matches.
fn assert_matches(store: &Store, query: &str, names: &[&str]) -> Result<()> {
    let filter = SessionFilter {
        query: Some(query.into()),
        ..Default::default()
    };
    let page = store.list_sessions(&filter)?;
    let mut listed: Vec<_> = page.sessions.iter().map(|s| s.id.clone()).collect();
    listed.sort();
    let mut hits: Vec<_> = store
        .search_global(query, &filter, None)?
        .into_iter()
        .map(|hit| hit.session_id)
        .collect();
    hits.sort();
    let expected: Vec<_> = names.iter().map(|name| format!("codex:{name}")).collect();
    assert_eq!(listed, expected, "list query {query:?}");
    assert_eq!(page.total, expected.len() as u64);
    assert_eq!(hits, expected, "global query {query:?}");
    Ok(())
}

#[test]
fn japanese_substrings_and_mixed_terms_match_within_one_body() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&[
        session("a", &["これは量子化の検証ですRust実装"]),
        session("b", &["これは 量子化 の 検証 です"]),
        session("c", &["量子化"]),
        session("d", &["量子の検証 Rust"]),
        session("e", &["量子化", "Rust検証"]),
        session("f", &["量子"]),
        session("g", &["化"]),
    ])?;
    assert_matches(&store, "量子化", &["a", "b", "c", "e"])?;
    assert_matches(&store, "量子", &["a", "b", "c", "d", "e", "f"])?;
    assert_matches(&store, "化", &["a", "b", "c", "e", "g"])?;
    assert_matches(&store, "量子化\u{3000}検証", &["a", "b"])?;
    assert_matches(&store, "量子 検証 化", &["a", "b"])?;
    assert_matches(&store, "量子化 Rust", &["a"])?;
    assert_matches(&store, "ですRust", &["a"])?;
    assert_matches(&store, "rust 検証 化 量子", &["a"])?;
    assert_matches(&store, "rust 検証 化 雪", &[])?;
    Ok(())
}

#[test]
fn english_substrings_case_and_diacritics() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&[
        session("a", &["scat Café"]),
        session("b", &["concatenation CAFE"]),
        session("c", &["Catapult résumé"]),
    ])?;
    assert_matches(&store, "cat", &["a", "b", "c"])?;
    assert_matches(&store, "CaT cafe", &["a", "b"])?;
    assert_matches(&store, "CAFÉ", &["a", "b"])?;
    assert_matches(&store, "RESUME", &["c"])?;
    Ok(())
}

#[test]
fn sub_trigram_decomposed_words_are_literal_even_in_mixed_queries() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&[
        session("a", &["anchor E\u{301}x cafe\u{301}"]),
        session("b", &["anchor éx café"]),
        session("c", &["e\u{301}x", "anchor"]),
        session("d", &["anchor ex cafe"]),
        session("e", &["a\u{30a}\u{323}z \u{300}\u{301}\u{327}"]),
    ])?;
    // Sub-trigrams fold ASCII case only. The two Unicode spellings remain distinct.
    assert_matches(&store, "e\u{301}x", &["a", "c"])?;
    assert_matches(&store, "anchor e\u{301}x", &["a"])?;
    assert_matches(&store, "éx", &["b"])?;
    assert_matches(&store, "a\u{30a}\u{323}z", &["e"])?;
    assert_matches(&store, "\u{300}\u{301}\u{327}", &["e"])?;
    // A full trigram still gets SQLite's case and diacritic folding.
    for query in ["café", "cafe\u{301}", "CAFE"] {
        assert_matches(&store, query, &["a", "b", "d"])?;
    }
    Ok(())
}

#[test]
fn embedded_nul_preserves_literal_matches_positions_and_pages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("search.db");
    let mut store = Store::open(&path)?;
    let body = format!(
        "before\0{}界\0\0検証 XY e\u{301}x anchor café{}",
        "長🌏".repeat(900),
        "後".repeat(600),
    );
    store.upsert_sessions(&[
        session("a", &[&body]),
        session("b", &[&body]),
        session("c", &["anchor", "界\0証"]),
    ])?;
    drop(store);
    let reader = Store::open_reader(&path)?;
    assert_matches(&reader, "界証", &[])?;
    assert_matches(&reader, "anchor", &["a", "b", "c"])?;
    for query in ["ANCHOR", "cafe", "cafe\u{301}"] {
        let hits = reader.search_global(query, &SessionFilter::default(), None)?;
        let sample = hits.iter().find(|hit| hit.session_id == "codex:a").unwrap();
        assert!(
            sample.snippet.contains("界  検証 XY e\u{301}x anchor café"),
            "{query:?}"
        );
    }
    for (query, literal) in [
        ("検", "検"),
        ("検証", "検証"),
        ("xy", "XY"),
        ("anchor 検証", "検証"),
        ("before e\u{301}x", "e\u{301}x"),
    ] {
        assert_matches(&reader, query, &["a", "b"])?;
        for (offset, name) in ["a", "b"].into_iter().enumerate() {
            let filter = SessionFilter {
                query: Some(query.into()),
                limit: Some(1),
                offset: Some(offset as u32),
                ..Default::default()
            };
            let page = reader.list_sessions(&filter)?;
            assert_eq!(page.total, 2);
            assert_eq!(page.sessions.len(), 1);
            assert_eq!(page.sessions[0].native_id, name);
            let hits = reader.search_global(query, &filter, None)?;
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].session_id, format!("codex:{name}"));
            let snippet = &hits[0].snippet;
            assert_eq!(snippet.chars().count(), 512);
            assert!(snippet.contains("界  検証 XY e\u{301}x anchor"));
            assert_eq!(snippet.split_once(literal).unwrap().0.chars().count(), 255);
        }
    }
    Ok(())
}

#[test]
fn nul_snippet_centers_folded_match_after_sentence_start() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    // FTS5 can start a snippet at the second x and truncate it at the NUL.
    let body = format!("x{}. x\0café{}", "前🌏".repeat(600), "後".repeat(600));
    store.upsert_sessions(&[session("folded", &[&body])])?;
    for query in ["CAFE", "cafe\u{301}"] {
        let hits = store.search_global(query, &SessionFilter::default(), None)?;
        assert_eq!(hits.len(), 1);
        let snippet = &hits[0].snippet;
        assert_eq!(snippet.chars().count(), 512);
        assert!(snippet.contains(". x café"));
        assert_eq!(snippet.split_once("café").unwrap().0.chars().count(), 255);
    }
    Ok(())
}

#[test]
fn nul_snippet_centers_first_folded_match_and_prefers_literal_spelling() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    let body = format!(
        "anchor\0{}résumé{}RÉSUMÉ{}",
        "🌏e\u{301}\0".repeat(400),
        "間".repeat(600),
        "後".repeat(600),
    );
    store.upsert_sessions(&[session("multiple", &[&body])])?;
    for (query, expected) in [("resume anchor", "résumé"), ("RÉSUMÉ anchor", "RÉSUMÉ")] {
        let hits = store.search_global(query, &SessionFilter::default(), None)?;
        assert_eq!(hits.len(), 1);
        let snippet = &hits[0].snippet;
        assert_eq!(snippet.chars().count(), 512);
        assert!(!snippet.contains('\0'));
        assert_eq!(snippet.split_once(expected).unwrap().0.chars().count(), 255);
    }
    Ok(())
}

#[test]
fn punctuation_is_literal_in_both_fallback_and_match() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&[
        session(
            "a",
            &[r#"a%b z_x q\r * [abc] "(foo)" a"b ' OR AND NOT NEAR 1=1 -- c++ _% \% test*"#],
        ),
        session("b", &["aXb ztx qtr abc foo test"]),
    ])?;
    for query in [
        "(",
        "%",
        "_",
        r"\",
        "*",
        "'",
        "\"",
        "a%",
        "_x",
        r"q\",
        "_%",
        r"\%",
        "a%b",
        "z_x",
        r"q\r",
        "test*",
        "[abc]",
        "\"(foo)\"",
        "a\"b",
        "c++",
        "AND",
        "NOT",
        "NEAR",
        "\" OR 1=1 --",
        "test %",
    ] {
        assert_matches(&store, query, &["a"])?;
    }
    for query in ["%%", "__", "a_", "%x", "ab*", "name:(*)", "test OR absent"] {
        assert_matches(&store, query, &[])?;
    }
    Ok(())
}

#[test]
fn validation_rejects_nul_and_excess_terms_without_truncation() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&[session("a", &["青空 blue"])])?;
    let limit = "青空 blue ".repeat(16);
    assert_matches(&store, &limit, &["a"])?;
    for (query, message) in [
        ("blue\0sky".to_string(), "NUL"),
        (format!("{limit}absent"), "32"),
    ] {
        let filter = SessionFilter {
            query: Some(query.clone()),
            ..Default::default()
        };
        for err in [
            store.list_sessions(&filter).unwrap_err(),
            store.search_global(&query, &filter, None).unwrap_err(),
        ] {
            assert!(err.to_string().contains(message), "{err}");
        }
    }
    for query in ["", " \t\n\u{3000}"] {
        let filter = SessionFilter {
            query: Some(query.into()),
            ..Default::default()
        };
        assert!(store.search_global(query, &filter, None)?.is_empty());
        assert_eq!(store.list_sessions(&filter)?.total, 1); // blank filter
    }
    Ok(())
}

#[test]
fn snippets_locate_matches_beyond_the_preview_in_full_tool_output() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    let mut sample = session("tool", &[""]);
    let output = format!(
        "{}量子化の検証 Xy %_ {}",
        "前🌏".repeat(900),
        "🍂後".repeat(400)
    );
    sample.events[0].kind = EventKind::ToolResult {
        call_id: "cmd".into(),
        tool_name: "bash".into(),
        is_error: false,
        exit_code: Some(0),
        output_preview: "前🌏…".into(),
        output_byte_len: output.len(),
        has_more: true,
        diff_preview: None,
    };
    sample.payloads.push(EventFullPayload {
        session_id: sample.summary.id.clone(),
        event_index: 0,
        output: Some(output),
        ..Default::default()
    });
    store.upsert_sessions(&[sample])?;
    for (query, expected) in [
        ("量", "量"),
        ("検証", "検証"),
        ("量子化", "量子化"),
        ("量子化 検証", "量子化の検証"),
        ("量子化 Xy", "Xy"),
        ("量子化 %_", "%_"),
        ("xy", "Xy"),
        ("%_", "%_"),
    ] {
        let hits = store.search_global(query, &SessionFilter::default(), None)?;
        assert_eq!(hits.len(), 1);
        let snippet = &hits[0].snippet;
        assert!(snippet.chars().count() <= 512);
        assert!(snippet.contains(expected), "{query:?}: {snippet}");
    }
    Ok(())
}

#[test]
fn ranked_hits_precede_earlier_rowids_even_with_a_short_term() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&[
        session(
            "a",
            &["量子化の検証はこれからです。追加の説明を含む長い文章です。"],
        ),
        session("b", &["量子化の検証"]),
    ])?;
    for query in ["量子化", "量子化 検証", "量子化 量"] {
        let hits = store.search_global(query, &SessionFilter::default(), Some(1))?;
        assert_eq!(hits[0].session_id, "codex:b");
    }
    Ok(())
}

#[test]
fn filtered_tied_pages_keep_event_rowid_and_session_id_order() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    let mut sessions = Vec::new();
    for name in ["z", "skipped", "a", "m"] {
        let mut sample = session(name, &["量子化の検証", "量子化の検証"]);
        sample.summary.model = Some(
            if name == "skipped" {
                "other"
            } else {
                "selected"
            }
            .into(),
        );
        sample.summary.cwd = Some("/project".into());
        sessions.push(sample);
    }
    store.upsert_sessions(&sessions)?;
    for query in ["検証", "量子化", "量子化 検証"] {
        let mut filter = SessionFilter {
            query: Some(query.into()),
            model: Some("selected".into()),
            project: Some("/project/".into()),
            harnesses: vec![HarnessKind::Codex],
            limit: Some(1),
            ..Default::default()
        };
        for (offset, name) in ["a", "m", "z"].iter().enumerate() {
            filter.offset = Some(offset as u32);
            let page = store.list_sessions(&filter)?;
            assert_eq!(page.total, 3);
            assert_eq!(page.sessions.len(), 1);
            assert_eq!(page.sessions[0].native_id, *name);
        }
        for (i, name) in ["z", "a", "m"].iter().enumerate() {
            filter.offset = Some(2 * i as u32);
            let hits = store.search_global(query, &filter, Some(2))?;
            assert_eq!(hits.len(), 2);
            for (index, hit) in hits.iter().enumerate() {
                assert_eq!(hit.session_id, format!("codex:{name}"));
                assert_eq!(hit.event_index, index as u32);
            }
        }
        filter.offset = Some(6);
        assert!(store.search_global(query, &filter, None)?.is_empty());
    }
    Ok(())
}

#[test]
fn append_refreshes_metadata_and_replacement_removes_stale_terms() -> Result<()> {
    use std::{fs, io::Write};
    use stratum_adapters::pi::PiAdapter;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("session.jsonl");
    let mut store = Store::open(":memory:")?;
    fs::write(
        &path,
        r#"{"type":"session","version":3,"id":"tail"}
{"type":"message","message":{"role":"user","content":"これは量子化の検証です"}}
{"type":"session_info","title":"以前の表題"}
"#,
    )?;
    store.sync_file(&PiAdapter, &path, false)?;
    let count = |store: &Store, query: &str| -> Result<_> {
        let filter = SessionFilter {
            query: Some(query.into()),
            ..Default::default()
        };
        Ok((
            store.list_sessions(&filter)?.total,
            store.search_global(query, &filter, None)?.len(),
        ))
    };
    assert_eq!(count(&store, "以前")?, (1, 0));
    fs::OpenOptions::new().append(true).open(&path)?.write_all(
        r#"{"type":"message","message":{"role":"user","content":"次は関数名の修正です"}}
{"type":"session_info","title":"新しい表題"}
"#
        .as_bytes(),
    )?;
    store.sync_file(&PiAdapter, &path, false)?;
    assert_eq!(count(&store, "以前")?, (0, 0));
    assert_eq!(count(&store, "新しい 表題")?, (1, 0));
    assert_eq!(count(&store, "量子化 検証")?, (1, 1));
    assert_eq!(count(&store, "関数名 修正")?, (1, 1));
    assert_eq!(count(&store, "関数名 検証")?, (0, 0));
    assert_eq!(
        store.search_global("修正", &SessionFilter::default(), None)?[0].event_index,
        1
    );

    fs::write(
        &path,
        r#"{"type":"session","version":3,"id":"tail"}
{"type":"message","message":{"role":"user","content":"別の記録です"}}
"#,
    )?;
    store.sync_file(&PiAdapter, &path, false)?;
    for query in ["量子化", "検証", "関数名", "修正", "表題"] {
        assert_eq!(count(&store, query)?, (0, 0));
    }
    assert_eq!(count(&store, "別 記録")?, (1, 1));
    Ok(())
}
