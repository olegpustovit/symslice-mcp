//! DAO for the `symbol_refs` and `import_targets` tables: per-file reference
//! records and the file each import specifier resolves to.

use rusqlite::{Connection, OptionalExtension, params};
use rustc_hash::FxHashMap;
use symslice_core::StoredReference;

use super::{IndexStore, SymbolRecord};

/// The stable id of `file` in `ref_files`, created on first use.
fn file_id(conn: &Connection, file: &str) -> anyhow::Result<i64> {
    conn.prepare_cached("INSERT OR IGNORE INTO ref_files (file_path) VALUES (?1)")?
        .execute([file])?;
    Ok(conn
        .prepare_cached("SELECT id FROM ref_files WHERE file_path = ?1")?
        .query_row([file], |row| row.get(0))?)
}

/// Replace the file's records. Call after its symbols are written: the
/// enclosing symbol is stored as its `symbols.row_id`.
pub(crate) fn replace_for_file(
    conn: &Connection,
    file: &str,
    refs: &[StoredReference],
) -> anyhow::Result<()> {
    let id = file_id(conn, file)?;
    conn.prepare_cached("DELETE FROM symbol_refs WHERE file_id = ?1")?
        .execute([id])?;
    let mut rows: FxHashMap<&str, Option<i64>> = FxHashMap::default();
    let mut lookup = conn.prepare_cached("SELECT row_id FROM symbols WHERE id = ?1")?;
    let mut values = Vec::with_capacity(refs.len());
    for row in refs {
        let enclosing = match row.enclosing.as_deref() {
            Some(symbol) => match rows.get(symbol) {
                Some(found) => *found,
                None => {
                    let found = lookup.query_row([symbol], |r| r.get(0)).optional()?;
                    rows.insert(symbol, found);
                    found
                }
            },
            None => None,
        };
        values.push((row, enclosing));
    }
    // One statement per BATCH rows: per-statement overhead dominated
    // single-row inserts on large repositories.
    let mut full = conn.prepare_cached(&insert_sql(BATCH))?;
    let (chunks, rest) = values.as_chunks::<BATCH>();
    for chunk in chunks {
        full.execute(rusqlite::params_from_iter(
            chunk
                .iter()
                .flat_map(|(row, enclosing)| bind(id, row, *enclosing)),
        ))?;
    }
    let mut single = conn.prepare_cached(&insert_sql(1))?;
    for (row, enclosing) in rest {
        single.execute(rusqlite::params_from_iter(bind(id, row, *enclosing)))?;
    }
    Ok(())
}

const BATCH: usize = 64;

fn insert_sql(rows: usize) -> String {
    let mut sql = String::from(
        "INSERT OR IGNORE INTO symbol_refs (file_id, line, col, name, enclosing, qualifier, specifier, flags) VALUES ",
    );
    for index in 0..rows {
        if index > 0 {
            sql.push(',');
        }
        sql.push_str("(?,?,?,?,?,?,?,?)");
    }
    sql
}

fn bind(
    file_id: i64,
    row: &StoredReference,
    enclosing: Option<i64>,
) -> [rusqlite::types::Value; 8] {
    use rusqlite::types::Value;
    let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::Text);
    [
        Value::Integer(file_id),
        Value::Integer(row.line.into()),
        Value::Integer(row.column.into()),
        Value::Text(row.name.clone()),
        enclosing.map_or(Value::Null, Value::Integer),
        text(&row.qualifier),
        text(&row.specifier),
        Value::Integer(row.flags.into()),
    ]
}

pub(crate) fn replace_import_targets(
    conn: &Connection,
    file: &str,
    targets: &[(String, String)],
) -> anyhow::Result<()> {
    conn.prepare_cached("DELETE FROM import_targets WHERE source_file = ?1")?
        .execute([file])?;
    let mut insert = conn.prepare_cached(
        "INSERT OR IGNORE INTO import_targets (source_file, specifier, target_file) VALUES (?1, ?2, ?3)",
    )?;
    for (specifier, target) in targets {
        insert.execute(params![file, specifier, target])?;
    }
    Ok(())
}

pub(crate) fn delete_for_file(conn: &Connection, file: &str) -> anyhow::Result<()> {
    conn.prepare_cached(
        "DELETE FROM symbol_refs WHERE file_id = (SELECT id FROM ref_files WHERE file_path = ?1)",
    )?
    .execute([file])?;
    conn.prepare_cached("DELETE FROM ref_files WHERE file_path = ?1")?
        .execute([file])?;
    conn.prepare_cached("DELETE FROM import_targets WHERE source_file = ?1 OR target_file = ?1")?
        .execute([file])?;
    Ok(())
}

/// A definition candidate for a referenced name.
#[derive(Debug, Clone)]
pub struct NamedSymbol {
    pub id: String,
    pub file_path: String,
    pub kind: String,
    pub qualified_name: String,
    pub start_line: u32,
    pub end_line: u32,
    pub signature: String,
}

impl IndexStore {
    /// Package declared by an indexed Go file.
    pub fn go_package(&self, file: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .open_read_only()?
            .prepare_cached(
                "SELECT qualifier FROM symbol_refs
             WHERE file_id = (SELECT id FROM ref_files WHERE file_path = ?1) AND name = ?2",
            )?
            .query_row(
                params![file, symslice_core::ref_flags::GO_PACKAGE_RECORD],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Every reference record whose name is `name`, as `(file, record)`.
    /// Records whose name matches `name` ignoring ASCII case; callers
    /// treat a case mismatch as lexical.
    pub fn references_named(&self, name: &str) -> anyhow::Result<Vec<(String, StoredReference)>> {
        self.named_references(name, 0)
    }

    /// Import bindings for a name, used to follow re-exports.
    pub fn imports_named(&self, name: &str) -> anyhow::Result<Vec<(String, StoredReference)>> {
        self.named_references(name, symslice_core::ref_flags::IMPORT)
    }

    fn named_references(
        &self,
        name: &str,
        flag: u32,
    ) -> anyhow::Result<Vec<(String, StoredReference)>> {
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached(
            "SELECT f.file_path, r.line, r.col, s.id, r.qualifier, r.specifier, r.flags, r.name
               FROM symbol_refs r
               JOIN ref_files f ON f.id = r.file_id
               LEFT JOIN symbols s ON s.row_id = r.enclosing
              WHERE r.name = ?1 COLLATE NOCASE AND (?2 = 0 OR r.flags & ?2 != 0) ORDER BY f.file_path, r.line, r.col",
        )?;
        let rows = stmt.query_map(params![name, flag], |row| {
            Ok((
                row.get::<_, String>(0)?,
                StoredReference {
                    name: row.get(7)?,
                    line: row.get(1)?,
                    column: row.get(2)?,
                    enclosing: row.get(3)?,
                    qualifier: row.get(4)?,
                    specifier: row.get(5)?,
                    flags: row.get(6)?,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Indexed symbols named `name`.
    pub fn symbols_named(&self, name: &str) -> anyhow::Result<Vec<NamedSymbol>> {
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, file_path, kind, qualified_name, start_line, end_line, signature
               FROM symbols WHERE name = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([name], |row| {
            Ok(NamedSymbol {
                id: row.get(0)?,
                file_path: row.get(1)?,
                kind: row.get(2)?,
                qualified_name: row.get(3)?,
                start_line: row.get(4)?,
                end_line: row.get(5)?,
                signature: row.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The published generation: `(index_version, indexed_at)`.
    pub fn index_generation(&self) -> anyhow::Result<(u32, String)> {
        let conn = self.open_read_only()?;
        Ok(conn
            .prepare_cached("SELECT index_version, indexed_at FROM repo_info LIMIT 1")?
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
            .unwrap_or_default())
    }

    /// The file `specifier` resolved to when `source_file` was indexed.
    pub fn import_target(
        &self,
        source_file: &str,
        specifier: &str,
    ) -> anyhow::Result<Option<String>> {
        let conn = self.open_read_only()?;
        Ok(conn
            .prepare_cached(
                "SELECT target_file FROM import_targets WHERE source_file = ?1 AND specifier = ?2",
            )?
            .query_row([source_file, specifier], |row| row.get(0))
            .optional()?)
    }
}

impl IndexStore {
    /// Call sites enclosed by one symbol, bounded by its file and line range.
    pub fn outgoing_calls(
        &self,
        symbol: &SymbolRecord,
        limit: u32,
    ) -> anyhow::Result<Vec<StoredReference>> {
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached(
            "SELECT name, line, col, qualifier, specifier, flags
               FROM symbol_refs
              WHERE file_id = (SELECT id FROM ref_files WHERE file_path = ?1)
                AND line BETWEEN ?2 AND ?3
                AND enclosing = (SELECT row_id FROM symbols WHERE id = ?4)
                AND flags & ?5 != 0
              ORDER BY line, col LIMIT ?6",
        )?;
        let rows = stmt.query_map(
            params![
                symbol.file_path,
                symbol.start_line,
                symbol.end_line,
                symbol.id,
                symslice_core::ref_flags::CALL,
                limit
            ],
            |row| {
                Ok(StoredReference {
                    name: row.get(0)?,
                    line: row.get(1)?,
                    column: row.get(2)?,
                    qualifier: row.get(3)?,
                    specifier: row.get(4)?,
                    flags: row.get(5)?,
                    enclosing: Some(symbol.id.clone()),
                })
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}
