// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The base protocol: messages framed by `Content-Length` headers.

use std::io;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

/// Longest header line accepted. Real headers are a few dozen bytes; the
/// limit only stops a stream of garbage from being buffered without end.
const MAX_HEADER_LINE: u64 = 64 * 1024;

/// Largest message body accepted.
const MAX_BODY: usize = 512 * 1024 * 1024;

/// Reads framed messages from a byte stream.
pub(crate) struct FrameReader<R> {
    reader: BufReader<R>,
    line: Vec<u8>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader: BufReader::with_capacity(64 * 1024, reader),
            line: Vec::with_capacity(128),
        }
    }

    /// The body of the next message, or `None` when the stream ended
    /// between two messages.
    ///
    /// Lines that are not headers are skipped: wrapper scripts and badly
    /// behaved servers print greetings to standard output before the first
    /// message, and that should not cost the user their language server.
    pub(crate) async fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut length: Option<usize> = None;
        loop {
            self.line.clear();
            let read = (&mut self.reader)
                .take(MAX_HEADER_LINE)
                .read_until(b'\n', &mut self.line)
                .await?;
            if read == 0 {
                return if length.is_some() {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the stream ended inside a message header",
                    ))
                } else {
                    Ok(None)
                };
            }
            if self.line.last() != Some(&b'\n') {
                if read as u64 >= MAX_HEADER_LINE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "a header line is longer than 64 KiB",
                    ));
                }
                // The stream ended in the middle of a line.
                return if length.is_some() {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the stream ended inside a message header",
                    ))
                } else {
                    Ok(None)
                };
            }
            let line = trim_line(&self.line);
            if line.is_empty() {
                match length.take() {
                    Some(length) => {
                        let mut body = vec![0; length];
                        self.reader.read_exact(&mut body).await?;
                        return Ok(Some(body));
                    }
                    // A blank line without a preceding header is noise.
                    None => continue,
                }
            }
            if let Some(value) = header_value(line, "content-length") {
                let parsed = std::str::from_utf8(value)
                    .ok()
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .filter(|length| *length <= MAX_BODY);
                match parsed {
                    Some(parsed) => length = Some(parsed),
                    None => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "invalid Content-Length header: {}",
                                String::from_utf8_lossy(value).trim()
                            ),
                        ));
                    }
                }
            }
        }
    }
}

/// `line` without its line terminator.
fn trim_line(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// The value of header `name` (given in lower case) if `line` is that header.
fn header_value<'a>(line: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let colon = line.iter().position(|b| *b == b':')?;
    let (key, value) = line.split_at(colon);
    key.trim_ascii()
        .eq_ignore_ascii_case(name.as_bytes())
        .then(|| &value[1..])
}

/// `body` with the header that frames it.
pub(crate) fn frame(body: &[u8]) -> Vec<u8> {
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut out = Vec::with_capacity(header.len() + body.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    async fn read_all(bytes: &[u8]) -> (Vec<String>, Option<io::ErrorKind>) {
        let mut reader = FrameReader::new(bytes);
        let mut messages = Vec::new();
        loop {
            match reader.read().await {
                Ok(Some(body)) => messages.push(String::from_utf8(body).unwrap()),
                Ok(None) => return (messages, None),
                Err(error) => return (messages, Some(error.kind())),
            }
        }
    }

    #[tokio::test]
    async fn frames_round_trip() {
        let mut stream = frame(br#"{"a":1}"#);
        stream.extend(frame("{\"ü\":\"🌍\"}".as_bytes()));
        stream.extend(frame(b""));
        let (messages, error) = read_all(&stream).await;
        assert_eq!(messages, [r#"{"a":1}"#, "{\"ü\":\"🌍\"}", ""]);
        assert_eq!(error, None);
        assert_eq!(frame(b"{}"), b"Content-Length: 2\r\n\r\n{}");
    }

    #[tokio::test]
    async fn headers_are_read_leniently() {
        let stream = b"content-length:2\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{}\
            CONTENT-LENGTH:   3  \n\n[1]";
        let (messages, error) = read_all(stream).await;
        assert_eq!(messages, ["{}", "[1]"]);
        assert_eq!(error, None);
    }

    #[tokio::test]
    async fn noise_before_a_message_is_skipped() {
        let mut stream = b"Starting server...\nINFO: listening on stdio\n\n".to_vec();
        stream.extend(frame(b"{}"));
        stream.extend(b"\r\n");
        stream.extend(frame(b"[]"));
        let (messages, error) = read_all(&stream).await;
        assert_eq!(messages, ["{}", "[]"]);
        assert_eq!(error, None);
    }

    #[tokio::test]
    async fn messages_arrive_whole_however_the_bytes_are_chunked() {
        let mut stream = frame(br#"{"jsonrpc":"2.0","method":"a"}"#);
        stream.extend(frame(br#"{"jsonrpc":"2.0","method":"b"}"#));
        for chunk in [1, 2, 3, 7, 19, 64] {
            let (mut writer, reader) = tokio::io::duplex(8);
            let bytes = stream.clone();
            let feeder = tokio::spawn(async move {
                for piece in bytes.chunks(chunk) {
                    writer.write_all(piece).await.unwrap();
                }
            });
            let mut reader = FrameReader::new(reader);
            let first = reader.read().await.unwrap().unwrap();
            let second = reader.read().await.unwrap().unwrap();
            assert_eq!(first, br#"{"jsonrpc":"2.0","method":"a"}"#);
            assert_eq!(second, br#"{"jsonrpc":"2.0","method":"b"}"#);
            assert!(reader.read().await.unwrap().is_none());
            feeder.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_truncated_stream_is_an_error_not_a_message() {
        // Ends inside the body.
        let (messages, error) = read_all(b"Content-Length: 10\r\n\r\n{}").await;
        assert!(messages.is_empty());
        assert_eq!(error, Some(io::ErrorKind::UnexpectedEof));
        // Ends inside the header block.
        let (_, error) = read_all(b"Content-Length: 2\r\n").await;
        assert_eq!(error, Some(io::ErrorKind::UnexpectedEof));
        let (_, error) = read_all(b"Content-Length: 2\r\nContent-Ty").await;
        assert_eq!(error, Some(io::ErrorKind::UnexpectedEof));
        // Ends cleanly, or in trailing noise.
        assert_eq!(read_all(b"").await, (vec![], None));
        assert_eq!(read_all(b"bye").await, (vec![], None));
    }

    #[tokio::test]
    async fn nonsense_lengths_are_rejected() {
        for header in [
            "Content-Length: twelve\r\n\r\n",
            "Content-Length: -1\r\n\r\n",
            "Content-Length: 99999999999999999999\r\n\r\n",
            "Content-Length: 4294967296000\r\n\r\n",
        ] {
            let (messages, error) = read_all(header.as_bytes()).await;
            assert!(messages.is_empty());
            assert_eq!(error, Some(io::ErrorKind::InvalidData), "{header}");
        }
        let long = vec![b'x'; 70 * 1024];
        let (_, error) = read_all(&long).await;
        assert_eq!(error, Some(io::ErrorKind::InvalidData));
    }
}
