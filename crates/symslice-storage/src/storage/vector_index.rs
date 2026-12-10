//! Dense-embedding helpers backed by `sqlite-vec` virtual tables.
//!
//! Storage owns the row_id ↔ stable_id resolution and transactional writes.
//! The root crate owns the embedder and chunk-text policy.

use rusqlite::{Connection, OptionalExtension, params, types::ValueRef};

use crate::error::StorageResult;

use super::schema::EMBEDDING_DIM;

/// One (stable_id, embedding) pair for batched inserts. The same shape is
/// reused for both code symbols and doc sections.
pub struct VectorRow<'a> {
    pub stable_id: &'a str,
    pub embedding: &'a [f32],
}

pub struct OwnedVectorRow {
    pub stable_id: String,
    pub embedding: Vec<f32>,
}

impl OwnedVectorRow {
    pub fn borrowed(&self) -> VectorRow<'_> {
        VectorRow {
            stable_id: &self.stable_id,
            embedding: &self.embedding,
        }
    }
}

/// Which domain a vec operation targets. Drives table names + the FK
/// column that joins back to the lexical row.
#[derive(Clone, Copy)]
pub enum Domain {
    Symbol,
    Section,
}

impl Domain {
    fn tables(self) -> (&'static str, &'static str, &'static str) {
        match self {
            // (lexical_table, vec_table, vec_pk_col)
            Self::Symbol => ("symbols", "vec_symbol_embeddings", "symbol_rowid"),
            Self::Section => ("sections", "vec_section_embeddings", "section_rowid"),
        }
    }
}

pub(super) fn vec_blob(embedding: &[f32]) -> StorageResult<Vec<u8>> {
    if embedding.len() != EMBEDDING_DIM {
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "embedding dim {} != expected {EMBEDDING_DIM}",
            embedding.len()
        ))
        .into());
    }
    let mut out = Vec::with_capacity(embedding.len() * 4);
    for v in embedding {
        out.extend_from_slice(&v.to_le_bytes());
    }
    Ok(out)
}

/// Replace vec rows for the given stable IDs. Row IDs are resolved from
/// the lexical table inside the same connection. Missing stable IDs are
/// silently skipped — the lexical insert is the source of truth.
pub fn upsert_vectors(
    conn: &Connection,
    domain: Domain,
    rows: &[VectorRow<'_>],
) -> StorageResult<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let (lex, vec, pk) = domain.tables();
    let mut id_stmt = conn.prepare_cached(&format!(
        "SELECT row_id, EXISTS(SELECT 1 FROM {vec}_rowids WHERE rowid = l.row_id)
         FROM {lex} l WHERE id = ?1"
    ))?;
    let mut del_stmt = conn.prepare_cached(&format!("DELETE FROM {vec} WHERE {pk} = ?1"))?;
    let mut ins_stmt = conn.prepare_cached(&format!(
        "INSERT INTO {vec}({pk}, embedding) VALUES (?1, ?2)"
    ))?;
    let mut written = 0usize;
    for row in rows {
        let previous = id_stmt
            .query_row(params![row.stable_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))
            })
            .optional()?;
        let Some((row_id, exists)) = previous else {
            continue;
        };
        if exists {
            del_stmt.execute(params![row_id])?;
        }
        ins_stmt.execute(params![row_id, vec_blob(row.embedding)?])?;
        written += 1;
    }
    Ok(written)
}

// sqlite-vec 0.1.9 default vec0 layout for our single float vector column.
// This reduces three blob opens per vector to three writes per 1,024 vectors.
const SYMBOL_CHUNK: usize = 1024;

#[derive(Default)]
pub(super) struct ColdSymbolVectors {
    ids: Vec<i64>,
    vectors: Vec<u8>,
}

impl ColdSymbolVectors {
    pub(super) fn supported(conn: &Connection) -> anyhow::Result<bool> {
        let version: String = conn.query_row("SELECT vec_version()", [], |row| row.get(0))?;
        Ok(cfg!(target_endian = "little") && version.trim_start_matches('v') == "0.1.9")
    }

    pub(super) fn append(
        &mut self,
        conn: &Connection,
        rows: &[OwnedVectorRow],
    ) -> anyhow::Result<()> {
        let mut lookup = conn.prepare_cached("SELECT row_id FROM symbols WHERE id=?1")?;
        for row in rows {
            let Some(id) = lookup
                .query_row([&row.stable_id], |r| r.get(0))
                .optional()?
            else {
                continue;
            };
            anyhow::ensure!(
                row.embedding.len() == EMBEDDING_DIM,
                "unexpected embedding dimension"
            );
            self.ids.push(id);
            self.vectors
                .extend(row.embedding.iter().flat_map(|value| value.to_le_bytes()));
            if self.ids.len() == SYMBOL_CHUNK {
                self.flush(conn)?;
            }
        }
        Ok(())
    }

    pub(super) fn flush(&mut self, conn: &Connection) -> anyhow::Result<()> {
        if self.ids.is_empty() {
            return Ok(());
        }
        let mut validity = [0u8; SYMBOL_CHUNK / 8];
        let mut rowids = [0u8; SYMBOL_CHUNK * 8];
        for (i, id) in self.ids.iter().enumerate() {
            validity[i / 8] |= 1 << (i % 8);
            rowids[i * 8..i * 8 + 8].copy_from_slice(&id.to_le_bytes());
        }
        self.vectors.resize(SYMBOL_CHUNK * EMBEDDING_DIM * 4, 0);
        let chunk = conn
            .prepare_cached(
                "INSERT INTO vec_symbol_embeddings_chunks(size, validity, rowids) VALUES(?1,?2,?3)",
            )?
            .insert(params![
                SYMBOL_CHUNK as i64,
                validity.as_slice(),
                rowids.as_slice()
            ])?;
        conn.prepare_cached(
            "INSERT INTO vec_symbol_embeddings_vector_chunks00(_rowid_,rowid,vectors) VALUES(?1,?1,?2)",
        )?.execute(params![chunk, self.vectors])?;
        let mut positions = conn.prepare_cached(
            "INSERT INTO vec_symbol_embeddings_rowids(rowid,chunk_id,chunk_offset) VALUES(?1,?2,?3)",
        )?;
        for (offset, id) in self.ids.iter().enumerate() {
            positions.execute(params![id, chunk, offset as i64])?;
        }
        self.ids.clear();
        self.vectors.clear();
        Ok(())
    }
}

/// Delete vec rows by stable id. Unknown IDs are silently ignored.
pub fn delete_vectors(
    conn: &Connection,
    domain: Domain,
    stable_ids: &[&str],
) -> StorageResult<usize> {
    if stable_ids.is_empty() {
        return Ok(0);
    }
    let (lex, vec, pk) = domain.tables();
    let mut id_stmt = conn.prepare_cached(&format!("SELECT row_id FROM {lex} WHERE id = ?1"))?;
    let mut del_stmt = conn.prepare_cached(&format!("DELETE FROM {vec} WHERE {pk} = ?1"))?;
    let mut n = 0usize;
    for sid in stable_ids {
        if let Ok(row_id) = id_stmt.query_row(params![*sid], |r| r.get::<_, i64>(0)) {
            n += del_stmt.execute(params![row_id])?;
        }
    }
    Ok(n)
}

/// KNN over dense embeddings. Joins back to the lexical table so callers
/// get stable IDs, not raw row IDs.
pub fn query_knn(
    conn: &Connection,
    domain: Domain,
    query: &[f32],
    k: usize,
) -> StorageResult<Vec<(String, f64)>> {
    let (lex, vec, pk) = domain.tables();
    let sql = format!(
        "SELECT s.id, v.distance \
         FROM {vec} v JOIN {lex} s ON s.row_id = v.{pk} \
         WHERE v.embedding MATCH ?1 AND k = ?2 \
         ORDER BY v.distance"
    );
    let blob = vec_blob(query)?;
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(params![blob, k as i64])?;
    let mut out = Vec::with_capacity(k);
    while let Some(row) = rows.next()? {
        let id: String = match row.get_ref(0)? {
            ValueRef::Text(t) => std::str::from_utf8(t).unwrap_or_default().to_string(),
            _ => continue,
        };
        let dist: f64 = row.get(1)?;
        out.push((id, dist));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn cold_chunks_are_readable_and_mutable_via_vec0() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("vectors.sqlite3");
        let conn = db::open_rw(&path).unwrap();
        if !ColdSymbolVectors::supported(&conn).unwrap() {
            return;
        }
        conn.execute_batch(
            "CREATE TABLE symbols (row_id INTEGER PRIMARY KEY, id TEXT UNIQUE);
             CREATE VIRTUAL TABLE vec_symbol_embeddings USING vec0(symbol_rowid INTEGER PRIMARY KEY, embedding FLOAT[256]);
             WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<1025)
             INSERT INTO symbols SELECT i, 's'||i FROM seq;",
        ).unwrap();
        let rows: Vec<_> = (1..=SYMBOL_CHUNK + 1)
            .map(|id| {
                let mut embedding = vec![0.0; EMBEDDING_DIM];
                embedding[0] = id as f32;
                OwnedVectorRow {
                    stable_id: format!("s{id}"),
                    embedding,
                }
            })
            .collect();
        let mut bulk = ColdSymbolVectors::default();
        let tx = conn.unchecked_transaction().unwrap();
        bulk.append(&tx, &rows).unwrap();
        bulk.flush(&tx).unwrap();
        tx.commit().unwrap();
        drop(conn);

        let conn = db::open_rw(&path).unwrap();
        let query = &rows[SYMBOL_CHUNK].embedding;
        let before = query_knn(&conn, Domain::Symbol, query, 2).unwrap();
        assert_eq!(
            before,
            [("s1025".to_owned(), 0.0), ("s1024".to_owned(), 1.0)]
        );
        assert_eq!(
            delete_vectors(&conn, Domain::Symbol, &["s1025"]).unwrap(),
            1
        );
        assert_eq!(
            query_knn(&conn, Domain::Symbol, query, 1).unwrap(),
            &before[1..]
        );
        upsert_vectors(&conn, Domain::Symbol, &[rows[SYMBOL_CHUNK].borrowed()]).unwrap();
        assert_eq!(query_knn(&conn, Domain::Symbol, query, 2).unwrap(), before);
    }

    #[test]
    fn sqlite_vec_available_and_roundtrips() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("t.sqlite3");
        let conn = db::open_rw(&path).unwrap();

        let vec_ver: String = conn
            .query_row("SELECT vec_version()", [], |r| r.get(0))
            .unwrap();
        assert!(!vec_ver.is_empty(), "vec_version should be non-empty");

        conn.execute_batch(
            "CREATE TABLE symbols (row_id INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE);
             CREATE VIRTUAL TABLE vec_symbol_embeddings USING vec0(symbol_rowid INTEGER PRIMARY KEY, embedding FLOAT[256]);",
        )
        .unwrap();
        conn.execute("INSERT INTO symbols(id) VALUES('a'), ('b')", [])
            .unwrap();

        let mut a = vec![0.0f32; EMBEDDING_DIM];
        a[0] = 1.0;
        let mut b = vec![0.0f32; EMBEDDING_DIM];
        b[1] = 1.0;
        upsert_vectors(
            &conn,
            Domain::Symbol,
            &[
                VectorRow {
                    stable_id: "a",
                    embedding: &a,
                },
                VectorRow {
                    stable_id: "b",
                    embedding: &b,
                },
            ],
        )
        .unwrap();

        let hits = query_knn(&conn, Domain::Symbol, &a, 2).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, "a", "nearest neighbor of a must be a");
    }
}
