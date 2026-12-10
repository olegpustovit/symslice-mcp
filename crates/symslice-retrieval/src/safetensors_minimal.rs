//! Read the single F32 matrix in the bundled Potion safetensors file.

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

#[derive(Deserialize)]
struct Header {
    embeddings: Matrix,
}

#[derive(Deserialize)]
struct Matrix {
    dtype: String,
    shape: [usize; 2],
    data_offsets: [usize; 2],
}

pub(super) fn read_matrix(bytes: &[u8]) -> Result<(usize, Vec<f32>)> {
    let (length, rest) = bytes
        .split_first_chunk()
        .context("missing safetensors header size")?;
    let length = usize::try_from(u64::from_le_bytes(*length))?;
    let (header, data) = rest
        .split_at_checked(length)
        .context("truncated safetensors header")?;
    let Header { embeddings: matrix } = serde_json::from_slice(header)?;
    let [rows, cols] = matrix.shape;
    ensure!(
        matrix.dtype == "F32" && rows > 0 && cols > 0,
        "expected an F32 matrix"
    );
    let [start, end] = matrix.data_offsets;
    ensure!(
        start == 0 && end == data.len(),
        "unexpected safetensors data offsets"
    );
    let (cells, remainder) = data.as_chunks::<4>();
    ensure!(
        rows.checked_mul(cols) == Some(cells.len()) && remainder.is_empty(),
        "embedding matrix size mismatch"
    );
    Ok((
        cols,
        cells.iter().copied().map(f32::from_le_bytes).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_truncated_or_overflowing_matrix() {
        let header = br#"{"embeddings":{"dtype":"F32","shape":[1,2],"data_offsets":[0,8]}}"#;
        let mut bytes = (header.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(header);
        assert!(read_matrix(&bytes).is_err());
        bytes.extend_from_slice(&[0; 8]);
        assert_eq!(read_matrix(&bytes).unwrap(), (2, vec![0.0, 0.0]));
        assert!(read_matrix(&[255; 8]).is_err());
    }
}
