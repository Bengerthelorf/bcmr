use std::path::Path;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Child;

use crate::core::compress;
use crate::core::error::BcmrError;
use crate::core::framing::{self, RecvHalf, SendHalf};
use crate::core::protocol::{
    CompressionAlgo, Message, CAP_AEAD, CAP_DEDUP, CAP_LZ4, CAP_PUT_OFFSET, CAP_SYNC, CAP_ZSTD,
    PROTOCOL_VERSION,
};
use crate::core::protocol_aead::Direction;
use crate::core::transport::ssh as ssh_transport;

mod ops;
mod paths;
mod pipelined;
mod pool;
mod promote;

#[cfg(any(test, feature = "test-support"))]
mod test_support;

pub use pool::ServeClientPool;

type BoxedReader = Box<dyn AsyncRead + Send + Unpin>;
type BoxedWriter = Box<dyn AsyncWrite + Send + Unpin>;

struct Transport {
    child: Child,
    _drain: Option<tokio::task::JoinHandle<()>>,
}

const CLIENT_CAPS: u8 = CAP_LZ4 | CAP_ZSTD | CAP_DEDUP | CAP_PUT_OFFSET;

const DEDUP_MIN_FILE_SIZE: u64 = 16 * 1024 * 1024;
const DEDUP_BLOCK_SIZE: usize = 4 * 1024 * 1024;

pub struct ServeClient {
    transport: Transport,
    reader: BoxedReader,
    writer: Option<BoxedWriter>,
    tx: Option<SendHalf>,
    rx: RecvHalf,
    algo: CompressionAlgo,
    dedup_enabled: bool,
    effective_caps: u8,
    poisoned: bool,
    remote_paths: Option<paths::RemotePaths>,
}

/// A file only counts as complete after its atomic publication succeeds.
#[derive(Clone, Copy)]
pub(crate) enum DownloadEvent {
    Started,
    Chunk { delta: u64, position: u64 },
    Verifying,
    Published,
}

#[derive(Clone, Copy)]
pub(crate) enum UploadEvent {
    Started,
    Chunk(u64),
    Sent,
}

#[derive(Debug, Clone)]
pub struct FileTransfer {
    pub remote: String,
    pub local: std::path::PathBuf,
    pub size: u64,
    pub metadata: Option<crate::core::file_metadata::PortableFileMetadata>,
}

impl ServeClient {
    pub async fn connect(ssh_target: &str) -> Result<Self, BcmrError> {
        Self::connect_with_caps(ssh_target, CLIENT_CAPS).await
    }

    pub async fn connect_with_caps(ssh_target: &str, caps: u8) -> Result<Self, BcmrError> {
        ssh_transport::handshake(ssh_target, |spawn| async move {
            let mut client = Self::from_ssh_spawn(spawn);
            client.remote_paths = Some(paths::RemotePaths::new(ssh_target));
            client.handshake(caps).await?;
            Ok(client)
        })
        .await
    }

    fn from_ssh_spawn(spawn: ssh_transport::SshSpawn) -> Self {
        let (tx, rx) = framing::plain_halves();
        Self {
            transport: Transport {
                child: spawn.child,
                _drain: None,
            },
            reader: Box::new(spawn.stdout),
            writer: Some(Box::new(spawn.stdin)),
            tx: Some(tx),
            rx,
            algo: CompressionAlgo::None,
            dedup_enabled: false,
            effective_caps: 0,
            poisoned: false,
            remote_paths: None,
        }
    }

    pub fn supports_put_offset(&self) -> bool {
        self.effective_caps & CAP_PUT_OFFSET != 0
    }

    pub fn supports_sync(&self) -> bool {
        self.effective_caps & CAP_SYNC != 0
    }

    async fn handshake(&mut self, caps: u8) -> Result<(), BcmrError> {
        self.handshake_with_key(caps, None).await
    }

    async fn handshake_with_key(
        &mut self,
        caps: u8,
        session_key: Option<&[u8; 32]>,
    ) -> Result<(), BcmrError> {
        self.send(&Message::Hello {
            version: PROTOCOL_VERSION,
            caps,
        })
        .await?;
        match self.recv().await? {
            Message::Welcome {
                version,
                caps: server_caps,
            } => {
                if version != PROTOCOL_VERSION {
                    return Err(BcmrError::InvalidInput(format!(
                        "incompatible serve protocol {version}, expected {PROTOCOL_VERSION}"
                    )));
                }
                let effective = caps & server_caps;
                self.algo = CompressionAlgo::negotiate(caps, server_caps);
                self.dedup_enabled = (effective & CAP_DEDUP) != 0;
                self.effective_caps = effective;
                if (effective & CAP_AEAD) != 0 {
                    let key = session_key.ok_or_else(|| {
                        BcmrError::CryptoFailure(
                            "server negotiated CAP_AEAD but client has no session key".into(),
                        )
                    })?;
                    let (tx, rx) = framing::aead_halves(
                        key,
                        Direction::ClientToServer,
                        Direction::ServerToClient,
                    )?;
                    self.tx = Some(tx);
                    self.rx = rx;
                } else if session_key.is_some() {
                    return Err(BcmrError::CryptoFailure(
                        "direct-TCP negotiated without CAP_AEAD — possible downgrade, refusing"
                            .into(),
                    ));
                }
                Ok(())
            }
            Message::Error { message } => Err(BcmrError::InvalidInput(message)),
            other => Err(BcmrError::InvalidInput(format!(
                "unexpected handshake response: {other:?}"
            ))),
        }
    }

    async fn send(&mut self, msg: &Message) -> Result<(), BcmrError> {
        if self.poisoned {
            return Err(BcmrError::InvalidInput(
                "ServeClient poisoned after a prior transfer error; drop and reconnect".into(),
            ));
        }
        let msg = self.normalize_message(msg).await?;
        let w = self
            .writer
            .as_mut()
            .ok_or_else(|| BcmrError::unexpected_eof("serve connection closed"))?;
        let tx = self.tx.as_mut().ok_or_else(BcmrError::send_framing_taken)?;
        tx.write_message(w, &msg).await?;
        w.flush().await?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<Message, BcmrError> {
        if self.poisoned {
            return Err(BcmrError::InvalidInput(
                "ServeClient poisoned after a prior transfer error; drop and reconnect".into(),
            ));
        }
        self.rx
            .read_message(&mut self.reader)
            .await?
            .ok_or_else(|| BcmrError::unexpected_eof("server closed connection unexpectedly"))
    }

    async fn recv_expect<T>(
        &mut self,
        label: &'static str,
        extract: impl FnOnce(Message) -> Result<T, Message>,
    ) -> Result<T, BcmrError> {
        match self.recv().await? {
            Message::Error { message } => Err(BcmrError::InvalidInput(message)),
            msg => extract(msg).map_err(|other| {
                BcmrError::InvalidInput(format!("unexpected {label} response: {other:?}"))
            }),
        }
    }

    async fn request_one<T>(
        &mut self,
        label: &'static str,
        request: &Message,
        extract: impl FnOnce(Message) -> Result<T, Message>,
    ) -> Result<T, BcmrError> {
        self.send(request).await?;
        self.recv_expect(label, extract).await
    }
}

impl Transport {
    async fn wait(&mut self) {
        let _ = self.child.wait().await;
    }
}

async fn write_file_data_frames<W>(
    writer: &mut W,
    tx: &mut SendHalf,
    data: &Path,
    range: std::ops::Range<u64>,
    algo: CompressionAlgo,
    on_chunk: &(impl Fn(u64) + ?Sized),
) -> Result<(), BcmrError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncSeekExt;
    let (mut file, snapshot) = crate::core::io::open_upload_source(data, range.end).await?;
    if range.start > 0 {
        file.seek(std::io::SeekFrom::Start(range.start)).await?;
    }
    let mut remaining = range
        .end
        .checked_sub(range.start)
        .ok_or_else(|| BcmrError::InvalidInput("upload offset past end of file".into()))?;
    let capacity = DEDUP_BLOCK_SIZE.min(crate::core::bandwidth::chunk_size());
    let mut buf = vec![0u8; remaining.min(capacity as u64) as usize];
    while remaining != 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n]).await?;
        crate::core::bandwidth::acquire(n).await;
        // Transfer ownership of the last (often only) buffer to the frame.
        let payload = if n as u64 == remaining {
            buf.truncate(n);
            std::mem::take(&mut buf)
        } else {
            buf[..n].to_vec()
        };
        let frame = compress::encode_block(algo, payload)?;
        tx.write_message(writer, &frame).await?;
        on_chunk(n as u64);
        remaining -= n as u64;
    }
    crate::core::io::confirm_upload_source(data, &snapshot).await
}

fn decode_hex32(hex: &str) -> Result<[u8; 32], BcmrError> {
    if hex.len() != 64 {
        return Err(BcmrError::InvalidInput(format!(
            "expected 64-char hex hash, got {} chars",
            hex.len()
        )));
    }
    let mut out = [0u8; 32];
    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, BcmrError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(BcmrError::InvalidInput(format!(
            "invalid hex character: {}",
            b as char
        ))),
    }
}
