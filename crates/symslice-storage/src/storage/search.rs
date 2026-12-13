//! BM25 and lightweight symbol search with token overlap reranking.

use rustc_hash::FxHashSet;

use rusqlite::types::Value as SqlValue;

use crate::db;
use crate::storage::SearchSymbol;

use super::IndexStore;
use super::row_utils::{push_exclude_clause, push_scope_clause, search_symbol_from_row};
use super::types::SearchCandidate;

fn exact_symbol_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SearchSymbol> {
    let mut symbol = search_symbol_from_row(row, 1.0)?;
    symbol.match_type = Some("exact".into());
    Ok(symbol)
}

fn prefix_query(tokens: &[String], all_terms: bool) -> String {
    tokens
        .iter()
        .map(|token| format!("{token}*"))
        .collect::<Vec<_>>()
        .join(if all_terms { " AND " } else { " OR " })
}

impl IndexStore {
    pub fn scope_has_files(&self, scope: &str) -> anyhow::Result<bool> {
        let conn = self.open_read_only()?;
        super::row_utils::scope_has_files(&conn, "files", scope)
    }

    pub fn has_large_symbol_index(&self) -> anyhow::Result<bool> {
        let conn = self.open_read_only()?;
        let row: i64 = conn.query_row("SELECT COALESCE(MAX(row_id),0) FROM symbols", [], |r| {
            r.get(0)
        })?;
        Ok(row >= super::dense_cache::MIN_ROWS)
    }

    /// Use exact, conjunctive FTS terms and rank a bounded posting sample for NL.
    pub fn search_symbols_bounded(
        &self,
        query: &str,
        kind: Option<&str>,
        scope: Option<&str>,
        exclude: &[String],
        limit: usize,
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        self.search_symbols_ranked(query, kind, scope, exclude, limit, false, true, true)
    }

    /// Look up the literal name or qualified name in the generation's symbol indexes.
    #[tracing::instrument(level = "debug", name = "query_sql_exact", skip_all)]
    pub fn search_exact_symbols(
        &self,
        query: &str,
        kind: Option<&str>,
        scope: Option<&str>,
        exclude: &[String],
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let mut sql = String::from(
            "SELECT id, kind, name, file_path, start_line, signature, summary
             FROM symbols s
             WHERE (s.name = ? OR s.qualified_name = ? OR s.qualified_name = ?)",
        );
        let mut params = vec![
            query.to_owned().into(),
            query.to_owned().into(),
            query.replace("::", ".").into(),
        ];
        if let Some(kind) = kind {
            sql.push_str(" AND s.kind = ?");
            params.push(kind.to_owned().into());
        }
        push_scope_clause(&mut sql, &mut params, "s.file_path", scope);
        push_exclude_clause(&mut sql, &mut params, "s.file_path", exclude);
        sql.push_str(" ORDER BY s.file_path, s.start_line, s.id LIMIT 50");
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            exact_symbol_from_row(row)
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Use the name postings to narrow case-insensitive lookup. The caller's
    /// predicate checks the complete identifier with Unicode simple folding.
    pub fn search_folded_symbols(
        &self,
        query: &str,
        kind: Option<&str>,
        scope: Option<&str>,
        exclude: &[String],
        matches_name: Box<dyn Fn(&str) -> bool + Send + std::panic::UnwindSafe>,
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        let terms = db::tokenize(query).join(" ");
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let mut sql = String::from(
            "SELECT s.id, s.kind, s.name, s.file_path, s.start_line, s.signature, s.summary
             FROM symbol_fts JOIN symbols s ON s.row_id = symbol_fts.rowid
             WHERE symbol_fts MATCH ? AND (folded_name(s.name) OR folded_name(s.qualified_name))",
        );
        let mut params = vec![format!("{{name qualified_name}}: \"{terms}\"").into()];
        if let Some(kind) = kind {
            sql.push_str(" AND s.kind = ?");
            params.push(kind.to_owned().into());
        }
        push_scope_clause(&mut sql, &mut params, "s.file_path", scope);
        push_exclude_clause(&mut sql, &mut params, "s.file_path", exclude);
        sql.push_str(" ORDER BY s.file_path, s.start_line, s.id LIMIT 50");
        let conn = self.open_read_only()?;
        conn.create_scalar_function(
            "folded_name",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            move |ctx| Ok(matches_name(ctx.get_raw(0).as_str()?)),
        )?;
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(params.iter()),
            exact_symbol_from_row,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Score distinct query terms against the indexed symbol bodies.
    pub fn search_symbol_text(
        &self,
        terms: &[String],
        kind: Option<&str>,
        scope: Option<&str>,
        exclude: &[String],
        limit: usize,
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        let clauses: Vec<_> = terms
            .iter()
            .flat_map(|term| db::tokenize(term))
            .map(|term| format!("\"{term}\""))
            .collect();
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        let mut sql = String::from(
            "SELECT s.id, s.kind, s.name, s.file_path, s.start_line, s.signature, s.summary
             FROM symbol_fts JOIN symbols s ON s.row_id = symbol_fts.rowid
             WHERE symbol_fts MATCH ?",
        );
        let mut params = vec![format!("source_text: ({})", clauses.join(" OR ")).into()];
        if let Some(kind) = kind {
            sql.push_str(" AND s.kind = ?");
            params.push(kind.to_owned().into());
        }
        push_scope_clause(&mut sql, &mut params, "s.file_path", scope);
        push_exclude_clause(&mut sql, &mut params, "s.file_path", exclude);
        sql.push_str(" ORDER BY bm25(symbol_fts, 0, 0, 0, 0, 0, 1), s.id LIMIT ?");
        params.push(SqlValue::Integer(limit as i64));
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            search_symbol_from_row(row, 0.0)
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn search_symbols(
        &self,
        query: &str,
        kind: Option<&str>,
        scope: Option<&str>,
        exclude: &[String],
        max_results: usize,
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        self.search_symbols_ex(query, kind, scope, exclude, max_results, false, false)
    }

    /// FIXUP T1.3: `name_only=true` restricts FTS MATCH to the `name` and
    /// `qualified_name` columns via FTS5's column-filter syntax, so body,
    /// signature, summary, and file-path features don't bleed into the
    /// rerank. The existing `search_symbols` entry point preserves the
    /// wide-recall behaviour.
    #[allow(clippy::too_many_arguments)]
    pub fn search_symbols_ex(
        &self,
        query: &str,
        kind: Option<&str>,
        scope: Option<&str>,
        exclude: &[String],
        max_results: usize,
        name_only: bool,
        all_terms: bool,
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        self.search_symbols_ranked(
            query,
            kind,
            scope,
            exclude,
            max_results,
            name_only,
            false,
            all_terms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn search_symbols_ranked(
        &self,
        query: &str,
        kind: Option<&str>,
        scope: Option<&str>,
        exclude: &[String],
        max_results: usize,
        name_only: bool,
        bounded: bool,
        all_terms: bool,
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        let query_tokens = db::tokenize(query);
        if query_tokens.is_empty() {
            return Ok(Vec::new());
        }

        let token_expr = if bounded {
            query_tokens
                .iter()
                .take(6)
                .map(|token| format!("\"{token}\""))
                .collect::<Vec<_>>()
                .join(" AND ")
        } else {
            prefix_query(&query_tokens, all_terms)
        };
        let fts_query = if name_only {
            // FTS5 column-filter: restrict the match to the two name columns.
            format!("{{name qualified_name}}: ({token_expr})")
        } else {
            token_expr
        };
        let row_limit = (max_results.clamp(1, 25) * 6) as i64;
        let sql_span = tracing::debug_span!("query_sql_search").entered();

        let conn = self.open_read_only()?;
        let mut sql = String::from(
            r#"
            SELECT
                s.id,
                s.kind,
                s.name,
                s.file_path,
                s.start_line,
                s.signature,
                s.summary,
                s.qualified_name,
                bm25(symbol_fts, 8.0, 6.0, 4.0, 3.0, 2.0, 1.0) AS rank
            FROM symbol_fts
            JOIN symbols s ON s.row_id = symbol_fts.rowid
            WHERE symbol_fts MATCH ?
        "#,
        );
        let mut params = vec![SqlValue::from(fts_query)];
        if let Some(kind) = kind {
            sql.push_str(" AND s.kind = ?");
            params.push(SqlValue::from(kind.to_string()));
        }
        push_scope_clause(&mut sql, &mut params, "s.file_path", scope);
        push_exclude_clause(&mut sql, &mut params, "s.file_path", exclude);
        sql.push_str(if bounded {
            " ORDER BY symbol_fts.rowid LIMIT ?"
        } else {
            " ORDER BY rank ASC LIMIT ?"
        });
        params.push(SqlValue::Integer(row_limit));
        let mut stmt = conn.prepare_cached(&sql)?;

        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(SearchCandidate {
                result: search_symbol_from_row(row, 0.0)?,
                qualified_name: row.get(7)?,
                raw_rank: row.get::<_, f64>(8)?,
            })
        })?;

        let mut seen_ids = FxHashSet::default();
        let mut candidates = Vec::new();
        for row in rows {
            let candidate = row?;
            if seen_ids.insert(candidate.result.id.clone()) {
                candidates.push(candidate);
            }
        }

        drop(sql_span);
        let _rank = tracing::debug_span!("query_rank").entered();
        let query_lower = query.to_ascii_lowercase();
        let mut reranked = candidates
            .into_iter()
            .map(|candidate| rerank_candidate(candidate, &query_tokens, &query_lower))
            .collect::<Vec<_>>();
        // FIXUP T1.4: deterministic tie-break — prefer shorter file paths
        // (less nested, easier to navigate) and shorter symbol names
        // (less likely to be a generic helper) before falling back to id
        // ordering. Without this, scores collapsing to the same value left
        // top-N rankings effectively random across runs.
        reranked.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| path_depth(&left.file).cmp(&path_depth(&right.file)))
                .then_with(|| left.name.len().cmp(&right.name.len()))
                .then_with(|| left.id.cmp(&right.id))
        });
        reranked.truncate(max_results.clamp(1, 25));
        Ok(reranked)
    }

    /// True pre-cap cardinality for the same BM25 WHERE clause as `search_symbols`.
    /// Returns `(total_matches, files_with_matches)`.
    #[tracing::instrument(level = "debug", name = "query_sql_count", skip_all)]
    pub fn count_symbols(
        &self,
        query: &str,
        kind: Option<&str>,
        scope: Option<&str>,
        exclude: &[String],
        all_terms: bool,
    ) -> anyhow::Result<(usize, usize)> {
        let query_tokens = db::tokenize(query);
        if query_tokens.is_empty() {
            return Ok((0, 0));
        }

        let fts_query = prefix_query(&query_tokens, all_terms);
        let conn = self.open_read_only()?;
        let mut sql = String::from(
            r#"
            SELECT COUNT(DISTINCT s.id), COUNT(DISTINCT s.file_path)
            FROM symbol_fts
            JOIN symbols s ON s.row_id = symbol_fts.rowid
            WHERE symbol_fts MATCH ?
        "#,
        );
        let mut params = vec![SqlValue::from(fts_query)];
        if let Some(kind) = kind {
            sql.push_str(" AND s.kind = ?");
            params.push(SqlValue::from(kind.to_string()));
        }
        push_scope_clause(&mut sql, &mut params, "s.file_path", scope);
        push_exclude_clause(&mut sql, &mut params, "s.file_path", exclude);
        let mut stmt = conn.prepare_cached(&sql)?;

        let (total, files): (i64, i64) = stmt
            .query_row(rusqlite::params_from_iter(params.iter()), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        Ok((total.max(0) as usize, files.max(0) as usize))
    }

    pub fn sum_file_sizes_for_paths(&self, paths: &[String]) -> anyhow::Result<u64> {
        if paths.is_empty() {
            return Ok(0);
        }

        let placeholders = std::iter::repeat_n("?", paths.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM files WHERE file_path IN ({placeholders})"
        );
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached(&sql)?;
        let total = stmt.query_row(rusqlite::params_from_iter(paths.iter()), |row| {
            row.get::<_, i64>(0)
        })?;
        Ok(total.max(0) as u64)
    }

    /// Substring name match (case-insensitive) for `search_catalog` fuzzy augmentation.
    pub fn search_symbols_name_contains(
        &self,
        needle: &str,
        kind: Option<&str>,
        scope: Option<&str>,
        max_results: usize,
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        let trimmed = needle.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        self.scan_symbols_by_scope(Some(trimmed), kind, scope, max_results.clamp(1, 100), 0.42)
    }

    /// Materialize search-shaped symbol rows for a specific id set.
    pub fn search_symbols_by_ids(&self, ids: &[String]) -> anyhow::Result<Vec<SearchSymbol>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id, kind, name, file_path, start_line, signature, summary
             FROM symbols
             WHERE id IN ({placeholders})"
        );
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |row| {
            search_symbol_from_row(row, 0.0)
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Bounded scan of symbols for fuzzy / relatedness tooling (not BM25-ranked).
    pub fn symbols_light_scan(
        &self,
        kind: Option<&str>,
        scope: Option<&str>,
        max_rows: usize,
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        self.scan_symbols_by_scope(None, kind, scope, max_rows.clamp(1, 20_000), 0.0)
    }

    /// Shared body for `search_symbols_name_contains` and `symbols_light_scan`.
    /// `needle = Some(s)` filters by case-insensitive name substring; `None`
    /// scans every row in the scope.
    fn scan_symbols_by_scope(
        &self,
        needle: Option<&str>,
        kind: Option<&str>,
        scope: Option<&str>,
        limit: usize,
        score: f64,
    ) -> anyhow::Result<Vec<SearchSymbol>> {
        let conn = self.open_read_only()?;
        let mut sql = String::from(
            r#"
            SELECT
                s.id,
                s.kind,
                s.name,
                s.file_path,
                s.start_line,
                s.signature,
                s.summary
            FROM symbols s
            WHERE (?1 IS NULL OR instr(lower(s.name), lower(?1)) > 0)
              AND (?2 IS NULL OR s.kind = ?2)"#,
        );
        let mut params = vec![
            needle.map(str::to_owned).into(),
            kind.map(str::to_owned).into(),
        ];
        push_scope_clause(&mut sql, &mut params, "s.file_path", scope);
        sql.push_str(" ORDER BY s.file_path, s.start_line, s.id LIMIT ?");
        params.push(SqlValue::Integer(limit as i64));
        let mut stmt = conn.prepare_cached(&sql)?;

        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            search_symbol_from_row(row, score)
        })?;

        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

fn rerank_candidate(
    candidate: SearchCandidate,
    query_tokens: &[String],
    query_lower: &str,
) -> SearchSymbol {
    let name_tokens = db::tokenize(&candidate.result.name);
    let qualified_tokens = db::tokenize(&candidate.qualified_name);
    let path_tokens = db::tokenize(&candidate.result.file);
    let summary_tokens = db::tokenize(&format!(
        "{} {} {}",
        candidate.result.summary, candidate.result.signature, candidate.qualified_name
    ));

    let name_overlap = overlap(query_tokens, &name_tokens);
    let qualified_overlap = overlap(query_tokens, &qualified_tokens);
    let path_overlap = overlap(query_tokens, &path_tokens);
    let summary_overlap = overlap(query_tokens, &summary_tokens);
    let fts_score = 1.0 / (1.0 + candidate.raw_rank.max(0.0));

    // FIXUP T1.4: short, common queries used to collapse top-10 to a flat
    // 0.10 because every overlap feature was zero. Add non-binary name
    // signals so prefix/substring matches still differentiate.
    let name_lower = candidate.result.name.to_ascii_lowercase();
    let qual_lower = candidate.qualified_name.to_ascii_lowercase();
    let trimmed_query = query_lower.trim();
    let name_prefix = if !trimmed_query.is_empty() && name_lower.starts_with(trimmed_query) {
        if name_lower.len() == trimmed_query.len() {
            1.0
        } else {
            0.7
        }
    } else if !trimmed_query.is_empty() && qual_lower.ends_with(trimmed_query) {
        0.5
    } else {
        0.0
    };
    let name_substring =
        if !trimmed_query.is_empty() && name_prefix == 0.0 && name_lower.contains(trimmed_query) {
            0.4
        } else {
            0.0
        };

    let exact_phrase = if format!(
        "{} {} {} {}",
        candidate.result.file,
        candidate.qualified_name,
        candidate.result.signature,
        candidate.result.summary
    )
    .to_ascii_lowercase()
    .contains(&query_tokens.join(" "))
    {
        0.08
    } else {
        0.0
    };

    let mut result = candidate.result;
    result.score = (0.30 * name_overlap
        + 0.18 * name_prefix
        + 0.10 * name_substring
        + 0.15 * qualified_overlap
        + 0.10 * path_overlap
        + 0.10 * summary_overlap
        + 0.07 * fts_score
        + exact_phrase)
        .min(1.0);
    result.match_type = None;
    result.subsequence_score = None;
    result.edit_similarity = None;
    result.edit_distance = None;
    result
}

fn overlap(query_tokens: &[String], candidate_tokens: &[String]) -> f64 {
    if query_tokens.is_empty() {
        return 0.0;
    }
    let candidate_set = candidate_tokens.iter().collect::<FxHashSet<_>>();
    let matched = query_tokens
        .iter()
        .filter(|token| candidate_set.contains(token))
        .count();
    matched as f64 / query_tokens.len() as f64
}

/// FIXUP T1.4: count slash-separated segments for the path-depth tie-break.
fn path_depth(path: &str) -> usize {
    path.bytes().filter(|b| *b == b'/').count()
}
