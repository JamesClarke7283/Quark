// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The wire format of the Debug Adapter Protocol: JSON bodies behind HTTP-like
//! headers, of which only `Content-Length` matters.

use std::io;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// The longest header line accepted. Real headers are a few dozen bytes; the
/// limit only keeps a confused adapter from filling memory.
const MAX_HEADER_LINE: u64 = 64 * 1024;

/// The largest message body accepted.
const MAX_BODY: u64 = 512 * 1024 * 1024;

/// Frame `message` for sending.
pub(crate) fn encode(message: &Value) -> Vec<u8> {
    let body = message.to_string();
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(body.as_bytes());
    frame
}

/// Read the next message.
///
/// Returns `Ok(None)` when the stream ends cleanly between messages. Lines
/// that are not headers (some adapters print a banner before they start
/// speaking the protocol) are skipped. A stream that ends inside a message,
/// a body that is not JSON, or an absurd length is an error.
pub(crate) async fn read_message<R>(reader: &mut R) -> io::Result<Option<Value>>
where
    R: AsyncBufRead + Unpin,
{
    let mut content_length: Option<u64> = None;
    let mut line = Vec::new();
    let mut read_anything = false;
    loop {
        line.clear();
        let read = (&mut *reader)
            .take(MAX_HEADER_LINE)
            .read_until(b'\n', &mut line)
            .await?;
        if read == 0 {
            return if read_anything && content_length.is_some() {
                Err(io::ErrorKind::UnexpectedEof.into())
            } else {
                Ok(None)
            };
        }
        read_anything = true;
        if line.last() != Some(&b'\n') {
            if read as u64 == MAX_HEADER_LINE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the debugger sent a header line that is too long",
                ));
            }
            // The stream ended in the middle of a line.
            return if content_length.is_some() {
                Err(io::ErrorKind::UnexpectedEof.into())
            } else {
                Ok(None)
            };
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            match content_length {
                Some(length) => {
                    if length > MAX_BODY {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("the debugger announced a message of {length} bytes"),
                        ));
                    }
                    // Invariant: `length` is at most `MAX_BODY`, which fits
                    // in `usize` on every supported platform.
                    let mut body = vec![0u8; length as usize];
                    reader.read_exact(&mut body).await?;
                    return serde_json::from_slice(&body)
                        .map(Some)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
                }
                // A stray blank line between messages.
                None => continue,
            }
        }
        if let Some((name, value)) = text.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
            && let Ok(length) = value.trim().parse::<u64>()
        {
            content_length = Some(length);
        }
        // Any other header, and any line that is not a header at all, is
        // ignored.
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A reader that hands out its data a few bytes at a time, to exercise
    //! partial reads.

    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };

    use tokio::io::{AsyncRead, ReadBuf};

    /// Yields `data` in pieces of at most `step` bytes, pretending to be not
    /// ready before each piece.
    pub(crate) struct Dribble {
        data: Vec<u8>,
        position: usize,
        step: usize,
        ready: bool,
    }

    impl Dribble {
        /// A reader over `data` returning `step` bytes per read.
        pub(crate) fn new(data: Vec<u8>, step: usize) -> Self {
            Self {
                data,
                position: 0,
                step: step.max(1),
                ready: false,
            }
        }
    }

    impl AsyncRead for Dribble {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if !self.ready {
                self.ready = true;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.ready = false;
            let end = (self.position + self.step)
                .min(self.data.len())
                .min(self.position + buf.remaining());
            buf.put_slice(&self.data[self.position..end]);
            self.position = end;
            Poll::Ready(Ok(()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::Dribble, *};
    use serde_json::json;
    use tokio::io::BufReader;

    async fn read_all(bytes: Vec<u8>, step: usize) -> io::Result<Vec<Value>> {
        let mut reader = BufReader::with_capacity(7, Dribble::new(bytes, step));
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).await? {
            messages.push(message);
        }
        Ok(messages)
    }

    #[test]
    fn messages_are_framed_with_their_byte_length() {
        let frame = encode(&json!({"seq": 1, "type": "request", "command": "threads"}));
        let text = String::from_utf8(frame).unwrap();
        let (header, body) = text.split_once("\r\n\r\n").unwrap();
        assert_eq!(header, format!("Content-Length: {}", body.len()));
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap(),
            json!({"seq": 1, "type": "request", "command": "threads"})
        );
        // The length counts bytes, not characters.
        let frame = encode(&json!({"text": "naïve ✓"}));
        let text = String::from_utf8(frame).unwrap();
        let (header, body) = text.split_once("\r\n\r\n").unwrap();
        assert_eq!(header, format!("Content-Length: {}", body.len()));
        assert!(body.len() > body.chars().count());
    }

    #[tokio::test]
    async fn messages_survive_any_fragmentation() {
        let first = json!({"seq": 1, "type": "event", "event": "initialized"});
        let second = json!({"seq": 2, "type": "event", "event": "output",
            "body": {"category": "stdout", "output": "héllo ✓\n"}});
        let mut bytes = encode(&first);
        bytes.extend(encode(&second));
        let total = bytes.len();
        for step in [1, 2, 3, 5, 16, 64, total] {
            let messages = read_all(bytes.clone(), step).await.unwrap();
            assert_eq!(messages, vec![first.clone(), second.clone()], "step {step}");
        }
    }

    #[tokio::test]
    async fn headers_are_case_insensitive_and_extra_headers_are_ignored() {
        let body = r#"{"type":"event","event":"stopped"}"#;
        let bytes = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length:  {}  \r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        assert_eq!(
            read_all(bytes, 4).await.unwrap(),
            vec![json!({"type": "event", "event": "stopped"})]
        );
        // Bare line feeds are accepted too.
        let bytes = format!("Content-Length: {}\n\n{body}", body.len()).into_bytes();
        assert_eq!(read_all(bytes, 3).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn banners_and_blank_lines_before_a_message_are_skipped() {
        let body = r#"{"type":"response","request_seq":1,"success":true,"command":"initialize"}"#;
        let bytes = format!(
            "Some Debugger 1.2 starting…\r\nwarning: not a header\r\n\r\n\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        let messages = read_all(bytes, 5).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["command"], "initialize");
    }

    #[tokio::test]
    async fn a_clean_end_of_stream_is_not_an_error() {
        assert!(read_all(Vec::new(), 1).await.unwrap().is_empty());
        // Trailing garbage without a message is not one either.
        assert!(read_all(b"goodbye\n".to_vec(), 2).await.unwrap().is_empty());
        assert!(
            read_all(b"no newline".to_vec(), 2)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_stream_that_ends_inside_a_message_is_an_error() {
        let full = encode(&json!({"type": "event", "event": "exited", "body": {"exitCode": 0}}));
        // Cut inside the body.
        let error = read_all(full[..full.len() - 5].to_vec(), 4)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        // Cut right after the length header, before the blank line.
        let error = read_all(b"Content-Length: 10\r\n".to_vec(), 4)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        let error = read_all(b"Content-Length: 10\r\n\r".to_vec(), 4)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn bodies_that_are_not_json_are_rejected() {
        let error = read_all(b"Content-Length: 5\r\n\r\nhello".to_vec(), 2)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn absurd_lengths_and_endless_header_lines_are_rejected() {
        let error = read_all(b"Content-Length: 99999999999\r\n\r\n".to_vec(), 8)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let endless = vec![b'x'; (MAX_HEADER_LINE + 10) as usize];
        let error = read_all(endless, 4096).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        // A length that is not a number is just another line to skip.
        let body = r#"{"ok":true}"#;
        let bytes = format!(
            "Content-Length: many\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        assert_eq!(read_all(bytes, 6).await.unwrap(), vec![json!({"ok": true})]);
    }

    #[tokio::test]
    async fn an_empty_body_is_rejected_rather_than_misread() {
        let error = read_all(b"Content-Length: 0\r\n\r\n".to_vec(), 3)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
