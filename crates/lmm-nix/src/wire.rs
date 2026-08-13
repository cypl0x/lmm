//! The Nix wire format primitives.
//!
//! Nix serialises everything — NAR archives, the `nix-store --serve` protocol,
//! and the daemon protocol — out of two primitives:
//!
//! * a 64-bit little-endian unsigned integer, and
//! * a byte string: a length as the above, the bytes, then zero padding to the
//!   next 8-byte boundary.
//!
//! Everything else is built by composing those two.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::Error;

/// Upper bound on a single string read off the wire.
///
/// The wire format is length-prefixed, so a hostile or corrupt peer can ask us
/// to allocate an arbitrary buffer before we have read a single byte of
/// payload. Field-sized reads are capped; bulk payloads (file contents inside a
/// NAR) stream through a fixed buffer instead and are not subject to this.
pub const MAX_FIELD_LEN: u64 = 16 * 1024 * 1024;

const PAD: [u8; 8] = [0u8; 8];

#[inline]
pub(crate) fn padding_for(len: usize) -> usize {
    // Strings are padded up to a multiple of 8 bytes.
    (8 - (len % 8)) % 8
}

/// Read a 64-bit little-endian integer.
pub async fn read_u64<R: AsyncRead + Unpin>(r: &mut R) -> Result<u64, Error> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf).await?;
    Ok(u64::from_le_bytes(buf))
}

/// Write a 64-bit little-endian integer.
pub async fn write_u64<W: AsyncWrite + Unpin>(w: &mut W, v: u64) -> Result<(), Error> {
    w.write_all(&v.to_le_bytes()).await?;
    Ok(())
}

/// Read a length-prefixed, 8-byte-padded byte string.
pub async fn read_bytes<R: AsyncRead + Unpin>(r: &mut R, max: u64) -> Result<Vec<u8>, Error> {
    let len = read_u64(r).await?;
    if len > max {
        return Err(Error::FieldTooLarge { len, max });
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf).await?;
    skip_padding(r, len as usize).await?;
    Ok(buf)
}

/// Read a length-prefixed, padded string and validate it as UTF-8.
pub async fn read_string<R: AsyncRead + Unpin>(r: &mut R, max: u64) -> Result<String, Error> {
    let raw = read_bytes(r, max).await?;
    String::from_utf8(raw).map_err(|_| Error::NotUtf8)
}

/// Write a length-prefixed, padded byte string.
pub async fn write_bytes<W: AsyncWrite + Unpin>(w: &mut W, data: &[u8]) -> Result<(), Error> {
    write_u64(w, data.len() as u64).await?;
    w.write_all(data).await?;
    let pad = padding_for(data.len());
    if pad > 0 {
        w.write_all(&PAD[..pad]).await?;
    }
    Ok(())
}

/// Write a length-prefixed, padded string.
pub async fn write_str<W: AsyncWrite + Unpin>(w: &mut W, s: &str) -> Result<(), Error> {
    write_bytes(w, s.as_bytes()).await
}

/// Consume the zero padding that follows a string of `len` bytes.
///
/// Nix rejects non-zero padding, and so do we: it is a reliable signal that the
/// stream has desynchronised.
pub async fn skip_padding<R: AsyncRead + Unpin>(r: &mut R, len: usize) -> Result<(), Error> {
    let pad = padding_for(len);
    if pad == 0 {
        return Ok(());
    }
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf[..pad]).await?;
    if buf[..pad].iter().any(|&b| b != 0) {
        return Err(Error::NonZeroPadding);
    }
    Ok(())
}

/// Read a length-prefixed list of strings.
pub async fn read_string_list<R: AsyncRead + Unpin>(
    r: &mut R,
    max_items: u64,
) -> Result<Vec<String>, Error> {
    let count = read_u64(r).await?;
    if count > max_items {
        return Err(Error::FieldTooLarge {
            len: count,
            max: max_items,
        });
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        out.push(read_string(r, MAX_FIELD_LEN).await?);
    }
    Ok(out)
}

/// Write a length-prefixed list of strings.
pub async fn write_string_list<W, I, S>(w: &mut W, items: I) -> Result<(), Error>
where
    W: AsyncWrite + Unpin,
    I: IntoIterator<Item = S>,
    I::IntoIter: ExactSizeIterator,
    S: AsRef<str>,
{
    let iter = items.into_iter();
    write_u64(w, iter.len() as u64).await?;
    for item in iter {
        write_str(w, item.as_ref()).await?;
    }
    Ok(())
}

/// Read a boolean, which Nix encodes as a 64-bit integer.
pub async fn read_bool<R: AsyncRead + Unpin>(r: &mut R) -> Result<bool, Error> {
    Ok(read_u64(r).await? != 0)
}

/// Write a boolean as a 64-bit integer.
pub async fn write_bool<W: AsyncWrite + Unpin>(w: &mut W, v: bool) -> Result<(), Error> {
    write_u64(w, u64::from(v)).await
}

/// Read a string and assert it matches `expected`.
///
/// The NAR grammar is full of literal tokens (`"("`, `"type"`, `"entry"`, …);
/// this turns a mismatch into a diagnosable error rather than a silent
/// desynchronisation.
pub async fn expect_str<R: AsyncRead + Unpin>(r: &mut R, expected: &str) -> Result<(), Error> {
    let got = read_string(r, MAX_FIELD_LEN).await?;
    if got != expected {
        return Err(Error::UnexpectedToken {
            expected: expected.to_string(),
            got,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn padding_rounds_up_to_eight() {
        assert_eq!(padding_for(0), 0);
        assert_eq!(padding_for(1), 7);
        assert_eq!(padding_for(7), 1);
        assert_eq!(padding_for(8), 0);
        assert_eq!(padding_for(9), 7);
    }

    #[tokio::test]
    async fn string_roundtrips_through_padding() {
        for s in ["", "a", "nix-archive-1", "12345678", "123456789"] {
            let mut buf = Vec::new();
            write_str(&mut buf, s).await.unwrap();
            assert_eq!(buf.len() % 8, 0, "encoded {s:?} is not 8-byte aligned");

            let mut cur = Cursor::new(buf);
            let got = read_string(&mut cur, MAX_FIELD_LEN).await.unwrap();
            assert_eq!(got, s);
        }
    }

    #[tokio::test]
    async fn oversized_length_is_rejected_before_allocating() {
        // A hostile 16 EiB length prefix must not become an allocation.
        let mut buf = Vec::new();
        write_u64(&mut buf, u64::MAX).await.unwrap();

        let mut cur = Cursor::new(buf);
        let err = read_bytes(&mut cur, MAX_FIELD_LEN).await.unwrap_err();
        assert!(matches!(err, Error::FieldTooLarge { .. }), "got {err:?}");
    }

    #[tokio::test]
    async fn non_zero_padding_is_rejected() {
        // "a" followed by garbage padding instead of zeros.
        let mut buf = Vec::new();
        write_u64(&mut buf, 1).await.unwrap();
        buf.push(b'a');
        buf.extend_from_slice(&[0xff; 7]);

        let mut cur = Cursor::new(buf);
        let err = read_string(&mut cur, MAX_FIELD_LEN).await.unwrap_err();
        assert!(matches!(err, Error::NonZeroPadding), "got {err:?}");
    }

    #[tokio::test]
    async fn string_list_roundtrips() {
        let items = vec!["one".to_string(), "two".to_string(), "three".to_string()];
        let mut buf = Vec::new();
        write_string_list(&mut buf, &items).await.unwrap();

        let mut cur = Cursor::new(buf);
        let got = read_string_list(&mut cur, 1024).await.unwrap();
        assert_eq!(got, items);
    }
}
