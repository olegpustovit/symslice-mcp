//! One compact vector scan per published code generation. Large queries
//! rank quantized vectors in memory and read only the winning symbol IDs.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::{Connection, OptionalExtension};

use super::{EMBEDDING_DIM, IndexStore};
use crate::db;

// Keep the exact sqlite-vec lane on small indexes. Bound resident memory on
// large ones, including while a replaced generation is still serving a call.
pub(super) const MIN_ROWS: i64 = 65_536;
const MAX_ROWS: usize = 1_000_000;
// Scan the vector chunks by row ID, looking up their metadata by primary key.
// Ordering on c.chunk_id makes SQLite materialize the vector blobs in a sort.
const READ_CHUNKS: &str = "SELECT c.rowids,c.validity,v.vectors
    FROM vec_symbol_embeddings_vector_chunks00 v
    CROSS JOIN vec_symbol_embeddings_chunks c ON c.chunk_id=v.rowid ORDER BY v.rowid";

#[derive(Default)]
pub(super) struct DenseCache(Mutex<Option<Build>>);

type MatrixResult = Result<Matrix, String>;
type BuildResult = Arc<OnceLock<MatrixResult>>;
type Hits = Vec<(String, f64)>;

struct Build {
    generation: u32,
    result: BuildResult,
}

enum Lane {
    Sql,
    Waiting,
    Scan(BuildResult),
}

impl IndexStore {
    fn dense_lane(&self) -> anyhow::Result<Lane> {
        let mut slot = self
            .dense_cache
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let conn = self.open_read_only()?;
        let generation = generation(&conn)?;
        if let Some(build) = slot.as_ref() {
            if build.generation == generation {
                return Ok(Lane::Scan(build.result.clone()));
            }
            if build.result.get().is_none() {
                return Ok(Lane::Waiting);
            }
        }
        let high_water: i64 = conn.query_row(
            "SELECT COALESCE(MAX(rowid),0) FROM vec_symbol_embeddings_rowids",
            [],
            |row| row.get(0),
        )?;
        drop(conn);
        if high_water < MIN_ROWS {
            *slot = None;
            return Ok(Lane::Sql);
        }
        let result = BuildResult::default();
        let output = result.clone();
        let path = self.db_path.clone();
        std::thread::Builder::new()
            .name("symslice-vectors".into())
            .spawn(move || {
                let loaded = (|| -> anyhow::Result<Matrix> {
                    let mut conn = db::open_ro(&path)?;
                    let snapshot = conn.transaction()?;
                    Matrix::load(&snapshot)
                })();
                let _ = output.set(loaded.map_err(|error| format!("{error:#}")));
            })?;
        *slot = Some(Build {
            generation,
            result: result.clone(),
        });
        Ok(Lane::Scan(result))
    }

    /// None means the published generation's accelerator is still loading.
    #[tracing::instrument(level = "debug", name = "query_dense_knn", skip_all)]
    pub fn query_symbol_knn_ready(&self, query: &[f32], k: usize) -> anyhow::Result<Option<Hits>> {
        let lane = self.dense_lane()?;
        let matrix = match lane {
            Lane::Sql => return self.query_symbol_knn(query, k).map(Some),
            Lane::Waiting => return Ok(None),
            Lane::Scan(result) => result,
        };
        let matrix = match matrix.get() {
            Some(Ok(matrix)) => matrix,
            Some(Err(error)) => anyhow::bail!("dense vector cache: {error}"),
            None => return Ok(None),
        };
        let query_array = <&[f32; EMBEDDING_DIM]>::try_from(query)?;
        let q = Quantized::new(0, query_array);
        let candidates =
            tracing::debug_span!("query_dense_scan").in_scope(|| matrix.candidates(&q, k))?;
        let conn = self.open_read_only()?;
        let snapshot = conn.unchecked_transaction()?;
        if generation(&snapshot)? != matrix.generation {
            return Ok(None);
        }
        tracing::debug_span!("query_dense_ids")
            .in_scope(|| matching_ids(&snapshot, q.norm_sq, candidates))
            .map(Some)
    }
}

fn generation(conn: &Connection) -> rusqlite::Result<u32> {
    conn.query_row("SELECT index_version FROM repo_info LIMIT 1", [], |row| {
        row.get(0)
    })
}

struct Matrix {
    generation: u32,
    rows: Vec<Quantized>,
}

struct Quantized {
    values: [i8; EMBEDDING_DIM],
    scale: f32,
    norm_sq: f32,
    id: i64,
}

impl Quantized {
    fn new(id: i64, v: &[f32; EMBEDDING_DIM]) -> Self {
        let max = v.iter().fold(0.0_f32, |max, value| max.max(value.abs()));
        let gain = 127.0 / max.max(f32::MIN_POSITIVE);
        let values = v.map(|value| (value * gain).round() as i8);
        Self {
            id,
            values,
            scale: max / 127.0,
            norm_sq: v.iter().map(|value| value * value).sum(),
        }
    }
}

impl Matrix {
    #[tracing::instrument(level = "debug", name = "load_dense_matrix", skip_all)]
    fn load(conn: &Connection) -> anyhow::Result<Self> {
        // sqlite-vec stores the IDs and validity bits in the same slot order
        // as each fixed-width vector chunk. Read chunks in a single snapshot.
        let generation = generation(conn)?;
        let count = usize::try_from(conn.query_row(
            "SELECT COUNT(*) FROM vec_symbol_embeddings_rowids",
            [],
            |row| row.get::<_, i64>(0),
        )?)?;
        anyhow::ensure!(
            count <= MAX_ROWS,
            "accelerator capacity exceeded ({count} vectors)"
        );
        let mut rows = Vec::with_capacity(count);
        let mut statement = conn.prepare(READ_CHUNKS)?;
        let mut chunks = statement.query([])?;
        while let Some(row) = chunks.next()? {
            let ids = row.get_ref(0)?.as_blob()?;
            let validity = row.get_ref(1)?.as_blob()?;
            let vectors = row.get_ref(2)?.as_blob()?;
            anyhow::ensure!(
                ids.len() == validity.len() * 64 && vectors.len() == ids.len() * EMBEDDING_DIM / 2,
                "sqlite-vec chunk does not match the embedding dimension"
            );
            for (i, vector) in vectors
                .as_chunks::<{ EMBEDDING_DIM * 4 }>()
                .0
                .iter()
                .enumerate()
            {
                if validity[i / 8] & (1 << (i % 8)) == 0 {
                    continue;
                }
                let id = i64::from_le_bytes(ids[i * 8..i * 8 + 8].try_into().unwrap());
                let mut decoded = [0.0; EMBEDDING_DIM];
                for (value, bytes) in decoded.iter_mut().zip(vector.as_chunks::<4>().0) {
                    *value = f32::from_le_bytes(*bytes);
                }
                rows.push(Quantized::new(id, &decoded));
            }
        }
        anyhow::ensure!(
            rows.len() == count,
            "sqlite-vec row count changed while reading a snapshot"
        );
        Ok(Self { generation, rows })
    }

    fn candidates(&self, q: &Quantized, k: usize) -> anyhow::Result<BinaryHeap<Candidate>> {
        let retain = k.min(self.rows.len());
        if retain == 0 {
            return Ok(BinaryHeap::new());
        }
        let mut nearest = BinaryHeap::with_capacity(retain);
        let dot = dot_product();
        for (i, row) in self.rows.iter().enumerate() {
            if i % 1024 == 0 {
                crate::cancellation::check()?;
            }
            // Query norm is constant across the candidates.
            let distance =
                row.norm_sq - (dot(&q.values, &row.values) as f32 * q.scale * row.scale * 2.0);
            let candidate = Candidate {
                distance,
                id: row.id,
            };
            if nearest.len() < retain {
                nearest.push(candidate);
            } else if let Some(mut worst) = nearest.peek_mut()
                && candidate < *worst
            {
                *worst = candidate;
            }
        }
        Ok(nearest)
    }
}

fn matching_ids(
    conn: &Connection,
    query_norm_sq: f32,
    candidates: BinaryHeap<Candidate>,
) -> anyhow::Result<Hits> {
    let mut statement = conn.prepare_cached("SELECT id FROM symbols WHERE row_id=?1")?;
    let mut results = Vec::with_capacity(candidates.len());
    for candidate in candidates.into_sorted_vec() {
        if let Some(id) = statement
            .query_row([candidate.id], |row| row.get(0))
            .optional()?
        {
            let distance = (candidate.distance + query_norm_sq).max(0.0).sqrt();
            results.push((id, f64::from(distance)));
        }
    }
    Ok(results)
}

#[derive(Clone, Copy)]
struct Candidate {
    distance: f32,
    id: i64,
}

impl PartialEq for Candidate {
    fn eq(&self, rhs: &Self) -> bool {
        self.cmp(rhs).is_eq()
    }
}
impl Eq for Candidate {}
impl PartialOrd for Candidate {
    fn partial_cmp(&self, rhs: &Self) -> Option<Ordering> {
        Some(self.cmp(rhs))
    }
}
impl Ord for Candidate {
    fn cmp(&self, rhs: &Self) -> Ordering {
        self.distance
            .total_cmp(&rhs.distance)
            .then_with(|| self.id.cmp(&rhs.id))
    }
}

type Dot = fn(&[i8; EMBEDDING_DIM], &[i8; EMBEDDING_DIM]) -> i32;

fn dot_product() -> Dot {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // The feature check applies for the life of the process.
        return |a, b| unsafe { dot_avx2(a, b) };
    }
    dot_scalar
}

fn dot_scalar(a: &[i8; EMBEDDING_DIM], b: &[i8; EMBEDDING_DIM]) -> i32 {
    a.iter()
        .zip(b)
        .map(|(&a, &b)| i32::from(a) * i32::from(b))
        .sum()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_avx2(a: &[i8; EMBEDDING_DIM], b: &[i8; EMBEDDING_DIM]) -> i32 {
    use std::arch::x86_64::*;
    let mut accum = _mm256_setzero_si256();
    for i in (0..EMBEDDING_DIM).step_by(16) {
        // Each iteration loads a full 16-byte block without alignment requirements.
        let a = unsafe { _mm_loadu_si128(a.as_ptr().add(i).cast()) };
        let b = unsafe { _mm_loadu_si128(b.as_ptr().add(i).cast()) };
        accum = _mm256_add_epi32(
            accum,
            _mm256_madd_epi16(_mm256_cvtepi8_epi16(a), _mm256_cvtepi8_epi16(b)),
        );
    }
    let mut lanes = [0i32; 8];
    unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), accum) };
    lanes.iter().sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::vector_index;
    use rusqlite::params;

    #[test]
    fn accelerated_dot_agrees_with_scalar_for_signed_extremes() {
        let a = std::array::from_fn(|i| i as i8);
        let b = std::array::from_fn(|i| (i as i8).wrapping_mul(13));
        assert_eq!(dot_product()(&a, &b), dot_scalar(&a, &b));
    }

    #[test]
    fn loaded_chunks_skip_deleted_rows_and_rank_close_vectors() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("index.sqlite3");
        let conn = db::open_rw(&db_path)?;
        conn.execute_batch("CREATE TABLE repo_info(index_version); INSERT INTO repo_info VALUES(2);
             CREATE TABLE symbols(row_id INTEGER PRIMARY KEY, id TEXT UNIQUE);
             CREATE VIRTUAL TABLE vec_symbol_embeddings USING vec0(symbol_rowid INTEGER PRIMARY KEY,embedding FLOAT[256]);
             INSERT INTO symbols VALUES(1,'first'),(2,'second'),(3,'third');")?;
        let query = [0.25; EMBEDDING_DIM];
        for (row, value) in [(1, 0.26), (2, 0.25), (3, -0.5)] {
            conn.execute(
                "INSERT INTO vec_symbol_embeddings VALUES (?1,?2)",
                params![row, vector_index::vec_blob(&[value; EMBEDDING_DIM])?],
            )?;
        }
        conn.execute("DELETE FROM vec_symbol_embeddings WHERE symbol_rowid=3", [])?;
        let mut explain = conn.prepare(&format!("EXPLAIN QUERY PLAN {READ_CHUNKS}"))?;
        let plan = explain
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(
            plan.iter().all(|step| !step.contains("TEMP B-TREE")),
            "vector chunks must stream without materializing a sort: {plan:?}"
        );
        let matrix = Matrix::load(&conn)?;
        assert_eq!(matrix.rows.len(), 2);
        let quantized = Quantized::new(0, &query);
        let results = matching_ids(&conn, quantized.norm_sq, matrix.candidates(&quantized, 2)?)?;
        let exact = vector_index::query_knn(&conn, vector_index::Domain::Symbol, &query, 2)?;
        assert_eq!(results.len(), exact.len());
        for (estimate, original) in results.iter().zip(&exact) {
            assert_eq!(estimate.0, original.0);
            assert!((estimate.1 - original.1).abs() < 0.001);
        }
        Ok(())
    }
}
