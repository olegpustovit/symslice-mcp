//! Read the single F16 matrix in the bundled Potion safetensors file.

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

pub(super) fn read_matrix(bytes: &[u8]) -> Result<(usize, &[[u8; 2]])> {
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
        matrix.dtype == "F16" && rows > 0 && cols > 0,
        "expected an F16 matrix"
    );
    let [start, end] = matrix.data_offsets;
    ensure!(
        start == 0 && end == data.len(),
        "unexpected safetensors data offsets"
    );
    let (cells, remainder) = data.as_chunks::<2>();
    ensure!(
        rows.checked_mul(cols) == Some(cells.len()) && remainder.is_empty(),
        "embedding matrix size mismatch"
    );
    Ok((cols, cells))
}

#[inline]
pub(super) fn decode_f16(bytes: [u8; 2]) -> f32 {
    let bits = u32::from(u16::from_le_bytes(bytes));
    let sign = (bits & 0x8000) << 16;
    let exponent = bits & 0x7c00;
    let fraction = bits & 0x03ff;
    let magnitude = match exponent {
        0 => (fraction as f32 * (1.0 / 16_777_216.0)).to_bits(),
        0x7c00 => 0x7f80_0000 | (fraction << 13),
        _ => ((exponent | fraction) << 13) + 0x3800_0000,
    };
    f32::from_bits(sign | magnitude)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_binary16_values() {
        for (raw, expected) in [
            (0x8000_u16, -0.0_f32),
            (1, 2.0_f32.powi(-24)),
            (0x03ff, 1023.0 * 2.0_f32.powi(-24)),
            (0x0400, 2.0_f32.powi(-14)),
            (0x3c00, 1.0),
            (0xfbff, -65_504.0),
            (0x7c00, f32::INFINITY),
        ] {
            assert_eq!(decode_f16(raw.to_le_bytes()).to_bits(), expected.to_bits());
        }
        assert!(decode_f16(0x7e00_u16.to_le_bytes()).is_nan());
    }

    #[test]
    fn rejects_truncated_or_overflowing_matrix() {
        let header = br#"{"embeddings":{"dtype":"F16","shape":[1,2],"data_offsets":[0,4]}}"#;
        let mut bytes = (header.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(header);
        assert!(read_matrix(&bytes).is_err());
        bytes.extend_from_slice(&[0; 4]);
        assert_eq!(read_matrix(&bytes).unwrap(), (2, &[[0; 2]; 2][..]));
        assert!(read_matrix(&[255; 8]).is_err());
    }
}
