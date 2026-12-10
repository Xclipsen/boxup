//! Bounded subprocess output. Always drain discarded bytes to avoid pipe deadlocks.
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt};

pub(crate) async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    let mut truncated = false;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let keep = count.min(limit.saturating_sub(output.len()));
        output.extend_from_slice(&buffer[..keep]);
        truncated |= keep < count;
    }
    Ok((output, truncated))
}

pub(crate) async fn read_limited<R: AsyncRead + Unpin>(
    reader: R,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    let (bytes, truncated) = read_capped(reader, limit).await?;
    anyhow::ensure!(
        !truncated,
        "subprocess output exceeds the configured safety limit"
    );
    Ok(bytes)
}

pub(crate) async fn next_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> std::io::Result<Option<String>> {
    let mut line = Vec::new();
    let mut truncated = false;
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            if line.is_empty() && !truncated {
                return Ok(None);
            }
            break;
        }
        let end = buffer.iter().position(|b| *b == b'\n');
        let count = end.map_or(buffer.len(), |n| n + 1);
        let keep = count.min(limit.saturating_sub(line.len()));
        line.extend_from_slice(&buffer[..keep]);
        truncated |= keep < count;
        reader.consume(count);
        if end.is_some() {
            break;
        }
    }
    if truncated {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "subprocess line exceeds safety limit",
        ));
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).map(Some).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "subprocess line is not UTF-8",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn oversized_output_is_drained_and_next_line_survives() {
        let mut bytes = vec![b'x'; 200_000];
        bytes.extend_from_slice(b"\nnext\n");
        let mut reader = tokio::io::BufReader::new(bytes.as_slice());
        assert_eq!(
            next_line(&mut reader, 64).await.unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(
            next_line(&mut reader, 64).await.unwrap().as_deref(),
            Some("next")
        );
        let (retained, truncated) = read_capped(bytes.as_slice(), 128).await.unwrap();
        assert_eq!(retained.len(), 128);
        assert!(truncated);
        assert!(read_limited(bytes.as_slice(), 128).await.is_err());
    }
}
