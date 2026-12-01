use anyhow::{Context as _, Result, bail};

const HEADER_END: &[u8] = b"\r\n\r\n";
const CONTENT_LENGTH: &str = "content-length";

pub fn encode(message: &serde_json::Value) -> Vec<u8> {
    let body = message.to_string();
    let mut bytes = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    bytes.extend(body.into_bytes());
    bytes
}

#[derive(Debug, Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<serde_json::Value>> {
        self.buffer.extend_from_slice(bytes);
        let mut messages = Vec::new();
        while let Some(header_len) = find(&self.buffer, HEADER_END) {
            let body_start = header_len + HEADER_END.len();
            let body_len = content_length(&self.buffer[..header_len])?;
            if self.buffer.len() < body_start + body_len {
                break;
            }
            let body: Vec<u8> = self
                .buffer
                .drain(..body_start + body_len)
                .skip(body_start)
                .collect();
            messages.push(serde_json::from_slice(&body).context("parse a server message")?);
        }
        Ok(messages)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn content_length(header: &[u8]) -> Result<usize> {
    let header = std::str::from_utf8(header).context("the header is not UTF-8")?;
    for line in header.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            bail!("bad header line: {line}");
        };
        if name.trim().eq_ignore_ascii_case(CONTENT_LENGTH) {
            return value
                .trim()
                .parse()
                .with_context(|| format!("bad Content-Length: {}", value.trim()));
        }
    }
    bail!("the header has no Content-Length")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_one_message() {
        let message = json!({"jsonrpc": "2.0", "id": 1, "result": null});
        let mut decoder = Decoder::new();

        let messages = decoder.push(&encode(&message)).unwrap();

        assert_eq!(messages, vec![message]);
    }

    #[test]
    fn decodes_a_message_split_across_two_reads() {
        let message = json!({"jsonrpc": "2.0", "method": "initialized", "params": {}});
        let bytes = encode(&message);
        let mut decoder = Decoder::new();

        let first = decoder.push(&bytes[..10]).unwrap();
        let second = decoder.push(&bytes[10..]).unwrap();

        assert!(first.is_empty());
        assert_eq!(second, vec![message]);
    }

    #[test]
    fn decodes_two_messages_in_one_read() {
        let first = json!({"jsonrpc": "2.0", "id": 1, "result": "ä"});
        let second = json!({"jsonrpc": "2.0", "id": 2, "result": 2});
        let mut bytes = encode(&first);
        bytes.extend(encode(&second));
        let mut decoder = Decoder::new();

        let messages = decoder.push(&bytes).unwrap();

        assert_eq!(messages, vec![first, second]);
    }

    #[test]
    fn a_bad_header_is_an_error() {
        let mut decoder = Decoder::new();

        let result = decoder.push(b"Content-Length: abc\r\n\r\n{}");

        assert!(result.is_err());
    }
}
