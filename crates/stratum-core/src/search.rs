use anyhow::{ensure, Result};
use rusqlite::{types::Value, Connection, ErrorCode};
use std::borrow::Cow;

/// The text that `search` stores for a body, with each run of NULs as a space.
///
/// The trigram tokenizer of the bundled SQLite skips a NUL, but older versions stop
/// there. FTS5 deletes a row by tokenizing its stored body again, so an index with a
/// NUL is malformed to every version that disagrees with the one that wrote it. A
/// `rebuild` by an older `sqlite3` then breaks the index for Stratum.
pub(crate) fn indexable(body: &str) -> Cow<'_, str> {
    if !body.contains('\0') {
        return body.into();
    }
    // `snippet` looks back over blanks at every token, so a long run would be slow.
    let mut text = String::with_capacity(body.len());
    for part in body.split_inclusive('\0') {
        let kept = part.trim_end_matches('\0');
        text.push_str(kept);
        if kept.len() < part.len() && (!kept.is_empty() || text.is_empty()) {
            text.push(' ');
        }
    }
    text.into()
}

/// Raise this to check `search` once more in every index.
const REPAIR_REVISION: i64 = 1;

/// Rebuild a malformed index once, and bring bodies stored before `indexable` in line.
pub(crate) fn repair(db: &Connection) -> Result<()> {
    if db.execute(
        "INSERT OR IGNORE INTO search_repairs(revision) VALUES(?)",
        [REPAIR_REVISION],
    )? == 0
    {
        return Ok(());
    }
    match db.execute_batch("INSERT INTO search(search) VALUES('integrity-check');") {
        Err(err) if err.sqlite_error_code() == Some(ErrorCode::DatabaseCorrupt) => {
            db.execute_batch("INSERT INTO search(search) VALUES('rebuild');")?;
        }
        result => result?,
    }
    // Replacing a row removes its old tokens, so this has to follow the rebuild.
    let rows = db
        .prepare("SELECT rowid FROM search WHERE instr(body, char(0)) > 0")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    for rowid in rows {
        let body: String =
            db.query_row("SELECT body FROM search WHERE rowid=?", [rowid], |row| {
                row.get(0)
            })?;
        db.execute(
            "UPDATE search SET body=? WHERE rowid=?",
            (indexable(&body), rowid),
        )?;
    }
    Ok(())
}

// FTS5's unicode61 folding table maps these combining marks to zero with
// remove_diacritics=1. Other marks (including Japanese dakuten) still count.
fn trigram_chars(word: &str) -> impl Iterator<Item = char> + '_ {
    word.chars().filter(|c| {
        !matches!(c,
            '\u{300}'..='\u{304}' | '\u{306}'..='\u{30c}' | '\u{30f}' | '\u{311}'
            | '\u{31b}' | '\u{323}'..='\u{328}' | '\u{32d}'..='\u{32e}' | '\u{330}'..='\u{331}'
        )
    })
}

#[test]
fn combining_mark_routing_matches_the_bundled_tokenizer() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE VIRTUAL TABLE test USING fts5(body, tokenize='trigram remove_diacritics 1');",
    )?;
    for mark in ('\u{300}'..='\u{36f}').chain(['\u{3099}', '\u{309a}']) {
        let word = format!("a{mark}b");
        db.execute(
            "INSERT OR REPLACE INTO test(rowid,body) VALUES (1,?)",
            [&word],
        )?;
        let matched: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM test WHERE test MATCH ?)",
            [&word],
            |row| row.get(0),
        )?;
        assert_eq!(
            trigram_chars(&word).nth(2).is_some(),
            matched,
            "U+{:04X}",
            mark as u32
        );
    }
    Ok(())
}

/// Snippets rely on bodies without a NUL.
pub(crate) fn require_repaired(db: &Connection) -> Result<()> {
    ensure!(
        db.prepare("SELECT 1 FROM sqlite_schema WHERE name='search_repairs'")?
            .exists([])?
            && db
                .prepare("SELECT 1 FROM search_repairs WHERE revision=?")?
                .exists([REPAIR_REVISION])?,
        "Open this index for writing once to repair its search before reading"
    );
    Ok(())
}

/// Whitespace-separated literals must all occur in the same indexed body.
#[derive(Default)]
pub(crate) struct SearchTerms<'a> {
    phrases: Vec<String>,
    short: Vec<&'a str>,
}

impl<'a> SearchTerms<'a> {
    pub(crate) fn parse(query: &'a str) -> Result<Self> {
        ensure!(!query.contains('\0'), "search query cannot contain NUL");
        let mut terms = Self::default();
        for (i, word) in query.split_whitespace().enumerate() {
            ensure!(i < 32, "search query supports at most 32 terms");
            if trigram_chars(word).nth(2).is_some() {
                terms
                    .phrases
                    .push(format!("\"{}\"", word.replace('"', "\"\"")));
            } else {
                // FTS5 ignores phrases shorter than one trigram.
                terms.short.push(word);
            }
        }
        Ok(terms)
    }

    pub(crate) fn predicate(&self, args: &mut Vec<Value>) -> String {
        let mut predicates = Vec::new();
        if !self.phrases.is_empty() {
            predicates.push("search MATCH ?");
            args.push(self.phrases.join(" AND ").into());
        }
        for word in &self.short {
            // Skip copying the body for terms unaffected by ASCII folding.
            predicates.push(if word.bytes().any(|b| b.is_ascii_alphabetic()) {
                "instr(lower(search.body), ?) > 0"
            } else {
                "instr(search.body, ?) > 0"
            });
            args.push(word.to_ascii_lowercase().into());
        }
        predicates.join(" AND ")
    }

    pub(crate) fn order(&self) -> &'static str {
        if self.phrases.is_empty() {
            "search.rowid"
        } else {
            "search.rank, search.rowid"
        }
    }

    pub(crate) fn snippet_sql(&self, args: &mut Vec<Value>) -> &'static str {
        if let Some(word) = self.short.first() {
            args.push(word.to_ascii_lowercase().into());
            "substr(search.body, max(1, instr(lower(search.body), ?) - 255), 512)"
        } else {
            "substr(snippet(search,0,'','','…',64),1,512)"
        }
    }
}
