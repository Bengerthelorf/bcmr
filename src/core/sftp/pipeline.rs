//! Bounded SFTP v3 payload and metadata windows. See draft-ietf-secsh-filexfer-02 §6.1.
//! Replies can arrive out of order. A transport/framing failure or cancellation
//! poisons the session. An ordinary STATUS failure is reported after draining
//! the entire window, so the caller can still close and clean up its own stage.

use super::{
    wire, BcmrError, ExpectedReply, Handle, Reply, RequestGuard, SftpClient, StatusCode,
    MAX_IO_LEN, REQUEST_TIMEOUT,
};
use tokio::io::{AsyncRead, AsyncWriteExt};

const DEFAULT_REQUESTS: usize = 32;
const MAX_REQUESTS: usize = 128;
pub(crate) const MAX_WINDOW_LEN: usize = MAX_IO_LEN * MAX_REQUESTS;

pub(super) fn configured_requests() -> Result<usize, BcmrError> {
    match std::env::var("BCMR_SFTP_REQUESTS") {
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT_REQUESTS),
        value => value
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| (1..=MAX_REQUESTS).contains(n))
            .ok_or_else(|| {
                BcmrError::InvalidInput(format!("BCMR_SFTP_REQUESTS must be in 1..={MAX_REQUESTS}"))
            }),
    }
}

struct Window {
    first: u32,
    packets: Vec<u8>,
    expected: Vec<ExpectedReply>,
}

impl Window {
    fn new(first: u32, count: usize, payload: usize) -> Self {
        debug_assert!((1..=MAX_REQUESTS).contains(&count));
        Self {
            first,
            packets: Vec::with_capacity(payload + count * 32),
            expected: Vec::with_capacity(count),
        }
    }

    fn push_path(
        &mut self,
        kind: u8,
        expected: ExpectedReply,
        path: &str,
    ) -> Result<(), BcmrError> {
        let payload = super::path_payload(path)?;
        let id = self.first.wrapping_add(self.expected.len() as u32);
        self.packets
            .extend_from_slice(&((5 + payload.len()) as u32).to_be_bytes());
        self.packets.push(kind);
        self.packets.extend_from_slice(&id.to_be_bytes());
        self.packets.extend_from_slice(&payload);
        self.expected.push(expected);
        Ok(())
    }

    fn push(&mut self, handle: &[u8], offset: u64, len: usize, data: Option<&[u8]>) {
        let id = self.first.wrapping_add(self.expected.len() as u32);
        // type + id + handle string + offset + data length (or read length)
        let frame_len = 1 + 4 + 4 + handle.len() + 8 + 4 + data.map_or(0, <[u8]>::len);
        self.packets
            .extend_from_slice(&(frame_len as u32).to_be_bytes());
        self.packets.push(if data.is_some() {
            wire::WRITE
        } else {
            wire::READ
        });
        self.packets.extend_from_slice(&id.to_be_bytes());
        wire::put_string(handle, &mut self.packets);
        self.packets.extend_from_slice(&offset.to_be_bytes());
        self.packets.extend_from_slice(&(len as u32).to_be_bytes());
        if let Some(bytes) = data {
            self.packets.extend_from_slice(bytes);
            self.expected.push(ExpectedReply::Status);
        } else {
            self.expected.push(ExpectedReply::Data { max_len: len });
        }
    }
}

async fn receive<R: AsyncRead + Unpin>(
    input: &mut R,
    first: u32,
    expected: &[ExpectedReply],
) -> Result<Vec<Reply>, BcmrError> {
    let mut slots: Vec<Option<Reply>> = (0..expected.len()).map(|_| None).collect();
    for _ in expected {
        let bytes = wire::read_frame(input).await?;
        let id = u32::from_be_bytes(
            bytes
                .get(1..5)
                .ok_or_else(|| wire::invalid("truncated response ID"))?
                .try_into()
                .unwrap(),
        );
        let index = id.wrapping_sub(first) as usize;
        let slot = slots
            .get_mut(index)
            .ok_or_else(|| wire::invalid("response ID outside the current window"))?;
        if slot.is_some() {
            return Err(wire::invalid("duplicate response ID"));
        }
        *slot = Some(wire::decode_reply(&bytes, id, expected[index])?);
    }
    // Exactly one reply per distinct slot was received.
    Ok(slots.into_iter().flatten().collect())
}

impl SftpClient {
    async fn exchange_window(&mut self, batch: Window) -> Result<Vec<Reply>, BcmrError> {
        self.ensure_usable()?;
        self.next_id = self.next_id.wrapping_add(batch.expected.len() as u32);
        let mut guard = RequestGuard {
            client: self,
            complete: false,
        };
        let result = tokio::time::timeout(REQUEST_TIMEOUT, async {
            // Pump both directions concurrently. Waiting for a full write first
            // can deadlock against a peer with full stdout and stdin pipes.
            let client = &mut *guard.client;
            let writer = client.stdin.as_mut().expect("usable stdin pipe");
            let send = async {
                writer.write_all(&batch.packets).await?;
                writer.flush().await?;
                Ok::<_, BcmrError>(())
            };
            let (_, replies) = tokio::try_join!(
                send,
                receive(&mut client.stdout, batch.first, &batch.expected)
            )?;
            Ok(replies)
        })
        .await;
        match result {
            Ok(Ok(replies)) => {
                guard.complete = true;
                Ok(replies)
            }
            Ok(Err(e)) => Err(guard.client.with_diagnostics(e)),
            Err(_) => Err(guard.client.with_diagnostics(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "SFTP window timed out").into(),
            )),
        }
    }

    /// Group independent, read-only observations. All responses are drained
    /// before interpreting a STATUS, and no guard spans a namespace mutation.
    async fn read_paths<T, const N: usize>(
        &mut self,
        paths: [&str; N],
        kind: u8,
        expected: ExpectedReply,
        decode: fn(&mut Self, Reply) -> Result<T, BcmrError>,
    ) -> Result<[T; N], BcmrError> {
        let mut values = Vec::with_capacity(N);
        // A NAME response may be substantially larger than a DATA packet.
        for paths in paths.chunks(self.requests.min(8)) {
            let mut batch = Window::new(self.next_id, paths.len(), 0);
            for path in paths {
                batch.push_path(kind, expected, path)?;
            }
            for reply in self.exchange_window(batch).await? {
                values.push(decode(self, reply)?);
            }
        }
        values
            .try_into()
            .map_err(|_| self.protocol_error("incomplete metadata window"))
    }

    pub(crate) async fn lstats<const N: usize>(
        &mut self,
        paths: [&str; N],
    ) -> Result<[super::Attrs; N], BcmrError> {
        self.read_paths(paths, wire::LSTAT, ExpectedReply::Attrs, Self::decode_attrs)
            .await
    }

    pub(crate) async fn realpaths<const N: usize>(
        &mut self,
        paths: [&str; N],
    ) -> Result<[Vec<u8>; N], BcmrError> {
        self.read_paths(
            paths,
            wire::REALPATH,
            ExpectedReply::Names,
            Self::decode_realpath,
        )
        .await
    }

    /// Return only contiguous bytes. A short middle response switches the
    /// session to single reads. The next call resumes at the first missing byte.
    pub(crate) async fn read_window(
        &mut self,
        handle: &Handle,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, BcmrError> {
        let capacity = max_len.min(self.read_requests * MAX_IO_LEN);
        if offset.checked_add(capacity as u64).is_none() {
            return Err(BcmrError::InvalidInput(
                "SFTP read offset overflows u64".into(),
            ));
        }
        if capacity <= MAX_IO_LEN {
            return self.read(handle, offset, capacity).await;
        }
        let bytes = self.handle_bytes(handle)?;
        let mut window = Window::new(self.next_id, capacity.div_ceil(MAX_IO_LEN), 0);
        for start in (0..capacity).step_by(MAX_IO_LEN) {
            window.push(
                bytes,
                offset + start as u64,
                (capacity - start).min(MAX_IO_LEN),
                None,
            );
        }
        let replies = self.exchange_window(window).await?;
        self.assemble_window(capacity, replies)
    }

    pub(super) fn assemble_window(
        &mut self,
        capacity: usize,
        replies: Vec<Reply>,
    ) -> Result<Vec<u8>, BcmrError> {
        let mut result = Vec::with_capacity(capacity);
        let mut eof = false;
        for (index, reply) in replies.into_iter().enumerate() {
            match reply {
                Reply::Status(status) if status.code == StatusCode::Eof => eof = true,
                Reply::Status(status) => return Err(self.status_failure(status)),
                Reply::Data(_) if eof => {
                    return Err(self.protocol_error("DATA after EOF in read window"))
                }
                Reply::Data(data) if index * MAX_IO_LEN == result.len() => {
                    result.extend_from_slice(&data)
                }
                Reply::Data(_) => self.read_requests = 1,
                _ => unreachable!("read response checked by decoder"),
            }
        }
        Ok(result)
    }

    /// Only used on the private, non-append payload of a staged upload.
    /// Never replay a window after an ambiguous write or a server error.
    #[allow(dead_code)] // Used by the command binary.
    pub(crate) async fn write_window(
        &mut self,
        handle: &Handle,
        offset: u64,
        data: &[u8],
    ) -> Result<(), BcmrError> {
        if self.requests == 1 || data.len() <= MAX_IO_LEN {
            return self.write(handle, offset, data).await;
        }
        if offset.checked_add(data.len() as u64).is_none() {
            return Err(BcmrError::InvalidInput(
                "SFTP write offset overflows u64".into(),
            ));
        }
        let mut position = offset;
        for block in data.chunks(self.requests * MAX_IO_LEN) {
            let bytes = self.handle_bytes(handle)?;
            let mut window =
                Window::new(self.next_id, block.len().div_ceil(MAX_IO_LEN), block.len());
            for chunk in block.chunks(MAX_IO_LEN) {
                window.push(bytes, position, chunk.len(), Some(chunk));
                position += chunk.len() as u64;
            }
            for reply in self.exchange_window(window).await? {
                self.expect_ok(reply)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(id: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(9u32 + data.len() as u32).to_be_bytes());
        out.push(103); // SSH_FXP_DATA
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    #[tokio::test]
    async fn reordered_responses_and_wrapping_ids_map_to_their_own_lengths() {
        let stream = [response(0, b"a"), response(u32::MAX, b"data")].concat();
        let replies = receive(
            &mut stream.as_slice(),
            u32::MAX,
            &[
                ExpectedReply::Data { max_len: 4 },
                ExpectedReply::Data { max_len: 1 },
            ],
        )
        .await
        .unwrap();
        assert!(matches!(&replies[0], Reply::Data(d) if d == b"data"));
        assert!(matches!(&replies[1], Reply::Data(d) if d == b"a"));
    }

    #[tokio::test]
    async fn duplicate_unknown_truncated_and_wrong_length_responses_fail_closed() {
        for frames in [
            vec![response(4, b"a"), response(4, b"b")],
            vec![response(3, b"a"), response(5, b"b")],
            vec![response(5, b"too long"), response(4, b"data")],
            vec![response(4, b"data")],
            vec![vec![0, 0, 0, 2, 103, 4]],
        ] {
            let stream = frames.concat();
            assert!(receive(
                &mut stream.as_slice(),
                4,
                &[
                    ExpectedReply::Data { max_len: 4 },
                    ExpectedReply::Data { max_len: 1 }
                ]
            )
            .await
            .is_err());
        }
    }
}
