use anyhow::{ensure, Result};
use rusqlite::{types::Value, Connection, Row};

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
            // instr uses explicit lengths, including after embedded NULs.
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

    // Both SQLite text substr and FTS snippets can truncate context at NUL.
    // Read just these rows after pagination, borrowing the body so the sort
    // and the result page never buffer full tool outputs.
    pub(crate) fn nul_snippet(
        &self,
        db: &Connection,
        rowid: i64,
        first_word: &str,
    ) -> rusqlite::Result<String> {
        let extract = |row: &Row<'_>| {
            let position: usize = row.get(1)?;
            Ok(row
                .get_ref(0)?
                .as_str()?
                .chars()
                .skip(position.saturating_sub(256))
                .take(512)
                .map(|c| if c == '\0' { ' ' } else { c })
                .collect())
        };
        if let Some(word) = self.short.first() {
            return db
                .prepare_cached(
                    "SELECT body, instr(lower(body), lower(?)) FROM search WHERE rowid=?",
                )?
                .query_row((word, rowid), extract);
        }
        // Keep literal matches preferred. A folded match needs the original
        // FTS position: snippet() can start at a sentence and truncate at NUL.
        let phrase = self.phrases.first().ok_or(rusqlite::Error::InvalidQuery)?;
        fts_position::register(db)?;
        db.prepare_cached(
            "SELECT body, coalesce(nullif(instr(lower(body), lower(?)), 0),
                     stratum_match_position(search))
             FROM search WHERE rowid=? AND search MATCH ?",
        )?
        .query_row((first_word, rowid, phrase), extract)
    }
}

// SQLite's offsets() only supports FTS3/4. FTS5 exposes phrase positions in
// tokens, so ask the same tokenizer for the corresponding original byte range.
// This accounts for skipped NULs and combining marks without copying the body.
mod fts_position {
    use rusqlite::{ffi, Connection, Error, Result};
    use std::{
        ffi::{c_char, c_int, c_void},
        ptr,
    };

    pub(super) fn register(db: &Connection) -> Result<()> {
        const NAME: &std::ffi::CStr = c"stratum_match_position";
        let check = |rc| match rc {
            ffi::SQLITE_OK => Ok(()),
            _ => Err(Error::SqliteFailure(ffi::Error::new(rc), None)),
        };
        // SAFETY: This module owns the connection-local marker. SQLite writes
        // its FTS5 API pointer synchronously, and the statement is finalized
        // before the bound stack slot goes out of scope.
        unsafe {
            if db.get_clientdata::<bool, _>(NAME)?.is_some() {
                return Ok(());
            }
            let mut api: *mut ffi::fts5_api = ptr::null_mut();
            let mut stmt = ptr::null_mut();
            check(ffi::sqlite3_prepare_v2(
                db.handle(),
                c"SELECT fts5(?)".as_ptr(),
                -1,
                &mut stmt,
                ptr::null_mut(),
            ))?;
            let rc = ffi::sqlite3_bind_pointer(
                stmt,
                1,
                ptr::from_mut(&mut api).cast(),
                c"fts5_api_ptr".as_ptr(),
                None,
            );
            let rc = if rc == ffi::SQLITE_OK {
                ffi::sqlite3_step(stmt)
            } else {
                rc
            };
            ffi::sqlite3_finalize(stmt);
            if rc != ffi::SQLITE_ROW {
                return Err(Error::SqliteFailure(ffi::Error::new(rc), None));
            }
            let create = api
                .as_ref()
                .and_then(|a| a.xCreateFunction)
                .ok_or(Error::InvalidQuery)?;
            check(create(
                api,
                NAME.as_ptr(),
                ptr::null_mut(),
                Some(match_position),
                None,
            ))?;
            db.set_clientdata(NAME, Some(true))?;
        }
        Ok(())
    }

    struct Match {
        remaining: c_int,
        start: c_int,
        end: c_int,
    }

    unsafe extern "C" fn token(
        data: *mut c_void,
        flags: c_int,
        _: *const c_char,
        _: c_int,
        start: c_int,
        end: c_int,
    ) -> c_int {
        // SAFETY: xTokenize only calls us synchronously with the Match below.
        let target = unsafe { &mut *data.cast::<Match>() };
        if flags & ffi::FTS5_TOKEN_COLOCATED != 0 {
            return ffi::SQLITE_OK;
        }
        if target.remaining > 0 {
            target.remaining -= 1;
            return ffi::SQLITE_OK;
        }
        target.start = start;
        target.end = end;
        ffi::SQLITE_DONE
    }

    // Validate both byte boundaries and use the same 1-based character
    // position as instr(). The row reader checks the rest of the body's UTF-8.
    fn position(body: &[u8], start: c_int, end: c_int) -> Option<c_int> {
        if start < 0 || start >= end {
            return None;
        }
        let through_token = std::str::from_utf8(body.get(..end as usize)?).ok()?;
        let prefix = through_token.get(..start as usize)?;
        c_int::try_from(prefix.chars().count() + 1).ok()
    }

    #[test]
    fn checks_token_bounds_and_utf8() {
        let body = "🌏\0café".as_bytes();
        assert_eq!(position(body, 5, 10), Some(3));
        for (start, end) in [(-1, 5), (1, 5), (5, 5), (6, 5), (5, 9), (5, 11)] {
            assert_eq!(position(body, start, end), None);
        }
        assert_eq!(position(b"\xffabc", 1, 4), None);
    }

    unsafe extern "C" fn match_position(
        api: *const ffi::Fts5ExtensionApi,
        fts: *mut ffi::Fts5Context,
        ctx: *mut ffi::sqlite3_context,
        _: c_int,
        _: *mut *mut ffi::sqlite3_value,
    ) {
        // SAFETY: FTS5 supplies the API and both contexts for this invocation.
        // xColumnText's buffer and our callback state live through xTokenize.
        unsafe {
            let api = &*api;
            let (Some(first), Some(column), Some(tokenize)) =
                (api.xPhraseFirst, api.xColumnText, api.xTokenize)
            else {
                return ffi::sqlite3_result_error_code(ctx, ffi::SQLITE_ERROR);
            };
            let mut iter = std::mem::MaybeUninit::uninit();
            let (mut col, mut pos) = (-1, -1);
            let rc = first(fts, 0, iter.as_mut_ptr(), &mut col, &mut pos);
            if rc != ffi::SQLITE_OK {
                return ffi::sqlite3_result_error_code(ctx, rc);
            }
            if col != 0 || pos < 0 {
                return ffi::sqlite3_result_error_code(ctx, ffi::SQLITE_CORRUPT);
            }
            let (mut text, mut len) = (ptr::null(), 0);
            let rc = column(fts, col, &mut text, &mut len);
            if rc != ffi::SQLITE_OK {
                return ffi::sqlite3_result_error_code(ctx, rc);
            }
            if text.is_null() || len <= pos {
                return ffi::sqlite3_result_error_code(ctx, ffi::SQLITE_CORRUPT);
            }
            let mut target = Match {
                remaining: pos,
                start: -1,
                end: -1,
            };
            let rc = tokenize(
                fts,
                text,
                len,
                ptr::from_mut(&mut target).cast(),
                Some(token),
            );
            if rc != ffi::SQLITE_OK && rc != ffi::SQLITE_DONE {
                return ffi::sqlite3_result_error_code(ctx, rc);
            }
            // xColumnText supplies exactly len bytes, including embedded NULs.
            let body = std::slice::from_raw_parts(text.cast::<u8>(), len as usize);
            match position(body, target.start, target.end) {
                Some(pos) => ffi::sqlite3_result_int(ctx, pos),
                None => ffi::sqlite3_result_error_code(ctx, ffi::SQLITE_CORRUPT),
            }
        }
    }
}
