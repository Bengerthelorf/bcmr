use std::path::Path;

use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::core::compress;
use crate::core::error::BcmrError;
use crate::core::framing::SendHalf;
use crate::core::protocol::{ListEntry, Message};

use super::{
    decode_hex32, write_file_data_frames, BoxedWriter, ServeClient, DEDUP_BLOCK_SIZE,
    DEDUP_MIN_FILE_SIZE,
};

impl ServeClient {
    pub async fn stat(&mut self, path: &str) -> Result<(u64, u64, bool), BcmrError> {
        self.request_one(
            "stat",
            &Message::Stat {
                path: path.to_owned(),
            },
            |m| match m {
                Message::StatResponse {
                    size,
                    mtime,
                    is_dir,
                } => Ok((size, mtime as u64, is_dir)),
                other => Err(other),
            },
        )
        .await
        .map_err(|error| match error {
            // Older peers transport the OS error as text. Match only the
            // precise diagnostic, never permission/connection failures.
            BcmrError::InvalidInput(msg)
                if matches!(
                    msg.as_str(),
                    "No such file or directory (os error 2)"
                        | "The system cannot find the file specified. (os error 2)"
                        | "The system cannot find the path specified. (os error 3)"
                ) =>
            {
                BcmrError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, msg))
            }
            other => other,
        })
    }

    pub async fn list(&mut self, path: &str) -> Result<Vec<ListEntry>, BcmrError> {
        self.request_one(
            "list",
            &Message::List {
                path: path.to_owned(),
            },
            |m| match m {
                Message::ListResponse { entries } => Ok(entries),
                other => Err(other),
            },
        )
        .await
    }

    pub async fn hash(
        &mut self,
        path: &str,
        offset: u64,
        limit: Option<u64>,
    ) -> Result<[u8; 32], BcmrError> {
        let hex = self
            .request_one(
                "hash",
                &Message::Hash {
                    path: path.to_owned(),
                    offset,
                    limit,
                },
                |m| match m {
                    Message::HashResponse { hash } => Ok(hash),
                    other => Err(other),
                },
            )
            .await?;
        decode_hex32(&hex)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn get(
        &mut self,
        path: &str,
        offset: u64,
        on_data: impl Fn(&[u8]),
    ) -> Result<Option<[u8; 32]>, BcmrError> {
        self.send(&Message::Get {
            path: path.to_owned(),
            offset,
        })
        .await?;
        loop {
            match self.recv().await? {
                message @ (Message::Data { .. } | Message::DataCompressed { .. }) => {
                    let decoded = compress::decode_data_block(message)?;
                    for chunk in decoded.chunks(crate::core::bandwidth::chunk_size()) {
                        crate::core::bandwidth::acquire(chunk.len()).await;
                        on_data(chunk);
                    }
                }
                Message::Ok { hash } => {
                    return match hash {
                        Some(h) => decode_hex32(&h).map(Some),
                        None => Ok(None),
                    };
                }
                Message::Error { message } => return Err(BcmrError::InvalidInput(message)),
                other => {
                    return Err(BcmrError::InvalidInput(format!(
                        "unexpected get response: {other:?}"
                    )))
                }
            }
        }
    }

    #[allow(dead_code)] // Public library API. The CLI uses the progress-aware or adaptive variant.
    pub async fn put(&mut self, path: &str, data: &Path) -> Result<[u8; 32], BcmrError> {
        let size = tokio::fs::metadata(data).await?.len();
        self.put_with_progress(path, data, size, false, &|_| {}, &|_| {})
            .await
    }

    #[allow(dead_code)] // Public library API. The CLI uses the progress-aware or adaptive variant.
    pub async fn put_overwrite(&mut self, path: &str, data: &Path) -> Result<[u8; 32], BcmrError> {
        let size = tokio::fs::metadata(data).await?.len();
        self.put_with_progress(path, data, size, true, &|_| {}, &|_| {})
            .await
    }

    /// Report logical data bytes and cached bytes independently.
    pub async fn put_with_progress(
        &mut self,
        path: &str,
        data: &Path,
        size: u64,
        overwrite: bool,
        on_chunk: &(impl Fn(u64) + Sync),
        on_skip: &(impl Fn(u64) + Sync),
    ) -> Result<[u8; 32], BcmrError> {
        let result = async {
            self.send(&Message::Put {
                path: path.to_owned(),
                size,
                offset: 0,
                overwrite,
            })
            .await?;
            // A cache manifest must fit one frame. Rate-limited transfers need
            // smaller bursts than the fixed block size used by the cache.
            if !crate::core::bandwidth::is_enabled() && self.dedup_enabled && use_dedup(size) {
                self.put_with_dedup(data, size, on_chunk, on_skip).await?;
            } else {
                self.put_streaming(data, 0..size, on_chunk).await?;
            }
            self.send(&Message::Done).await?;
            let hex = self
                .recv_expect("put", |m| match m {
                    Message::Ok { hash } => Ok(hash),
                    other => Err(other),
                })
                .await?
                .ok_or_else(|| BcmrError::InvalidInput("put response missing hash".into()))?;
            decode_hex32(&hex)
        }
        .await;
        self.poisoned |= result.is_err();
        result
    }

    #[allow(dead_code)] // Public library API. The CLI uses the progress-aware or adaptive variant.
    pub async fn put_at(&mut self, path: &str, data: &Path, offset: u64) -> Result<(), BcmrError> {
        let size = tokio::fs::metadata(data).await?.len();
        self.put_at_with_progress(path, data, offset..size, &|_| {})
            .await
    }

    pub async fn put_at_with_progress(
        &mut self,
        path: &str,
        data: &Path,
        range: std::ops::Range<u64>,
        on_chunk: &(impl Fn(u64) + Sync),
    ) -> Result<(), BcmrError> {
        if range.start > range.end {
            return Err(BcmrError::InvalidInput(format!(
                "put_at: offset {} past local size {}",
                range.start, range.end
            )));
        }
        let result = async {
            self.send(&Message::Put {
                path: path.to_owned(),
                size: range.end,
                offset: range.start,
                overwrite: true,
            })
            .await?;
            self.put_streaming(data, range, on_chunk).await?;
            self.send(&Message::Done).await?;
            self.recv_expect("put_at", |m| match m {
                Message::Ok { .. } => Ok(()),
                other => Err(other),
            })
            .await
        }
        .await;
        self.poisoned |= result.is_err();
        result
    }

    async fn put_streaming(
        &mut self,
        data: &Path,
        range: std::ops::Range<u64>,
        on_chunk: &(impl Fn(u64) + Sync),
    ) -> Result<(), BcmrError> {
        let w = self.writer.as_mut().ok_or_else(BcmrError::writer_taken)?;
        let tx = self.tx.as_mut().ok_or_else(BcmrError::send_framing_taken)?;
        write_file_data_frames(w, tx, data, range, self.algo, on_chunk).await
    }

    #[allow(dead_code)]
    pub async fn put_chunked(
        &mut self,
        remote: &str,
        local: &Path,
        local_offset: u64,
        length: u64,
    ) -> Result<(), BcmrError> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};

        self.send(&Message::PutChunked {
            path: remote.to_owned(),
            offset: local_offset,
            length,
        })
        .await?;

        let algo = self.algo;
        let w = self.writer.as_mut().ok_or_else(BcmrError::writer_taken)?;
        let tx = self.tx.as_mut().ok_or_else(BcmrError::send_framing_taken)?;

        let mut file = File::open(local).await?;
        file.seek(std::io::SeekFrom::Start(local_offset)).await?;
        let mut remaining = length;
        let mut buf = vec![0u8; DEDUP_BLOCK_SIZE.min(crate::core::bandwidth::chunk_size())];
        while remaining > 0 {
            let want = remaining.min(buf.len() as u64) as usize;
            let n = file.read(&mut buf[..want]).await?;
            if n == 0 {
                return Err(BcmrError::InvalidInput(format!(
                    "local source truncated: expected {length} bytes from offset {local_offset}"
                )));
            }
            crate::core::bandwidth::acquire(n).await;
            let frame = compress::encode_block(algo, buf[..n].to_vec())?;
            tx.write_message(w, &frame).await?;
            remaining -= n as u64;
        }
        tx.write_message(w, &Message::Done).await?;
        w.flush().await?;

        self.recv_expect("PutChunked", |m| match m {
            Message::Ok { .. } => Ok(()),
            other => Err(other),
        })
        .await
    }

    #[allow(dead_code)]
    pub async fn get_chunked(
        &mut self,
        remote: &str,
        local: &Path,
        remote_offset: u64,
        local_offset: u64,
        length: u64,
    ) -> Result<(), BcmrError> {
        let destination = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(local)
            .await?
            .into_std()
            .await;
        self.get_chunked_to_file(
            remote,
            std::sync::Arc::new(destination),
            remote_offset,
            local_offset,
            length,
            &|_| {},
        )
        .await
    }

    pub(crate) async fn get_chunked_to_file(
        &mut self,
        remote: &str,
        destination: std::sync::Arc<std::fs::File>,
        remote_offset: u64,
        local_offset: u64,
        length: u64,
        on_chunk: &(impl Fn(u64) + Sync),
    ) -> Result<(), BcmrError> {
        self.send(&Message::GetChunked {
            path: remote.to_owned(),
            offset: remote_offset,
            length,
        })
        .await?;

        let mut written = 0u64;
        loop {
            match self.recv().await? {
                message @ (Message::Data { .. } | Message::DataCompressed { .. }) => {
                    let decoded = compress::decode_data_block(message)?;
                    let next_written = crate::core::protocol::checked_transfer_total(
                        written,
                        decoded.len(),
                        length,
                    )?;
                    let write_offset = local_offset.checked_add(written).ok_or_else(|| {
                        BcmrError::InvalidInput(
                            "get_chunked local write offset overflowed u64".into(),
                        )
                    })?;
                    if !crate::core::bandwidth::is_enabled() {
                        let file = std::sync::Arc::clone(&destination);
                        tokio::task::spawn_blocking(move || {
                            crate::core::atomic_file::positional_write_all(
                                &file,
                                &decoded,
                                write_offset,
                            )
                        })
                        .await??;
                        on_chunk(next_written - written);
                    } else {
                        let mut offset = write_offset;
                        for chunk in decoded.chunks(crate::core::bandwidth::chunk_size()) {
                            crate::core::bandwidth::acquire(chunk.len()).await;
                            let file = std::sync::Arc::clone(&destination);
                            let bytes = chunk.to_vec();
                            tokio::task::spawn_blocking(move || {
                                crate::core::atomic_file::positional_write_all(
                                    &file, &bytes, offset,
                                )
                            })
                            .await??;
                            on_chunk(chunk.len() as u64);
                            offset = offset.checked_add(chunk.len() as u64).ok_or_else(|| {
                                BcmrError::InvalidInput(
                                    "get_chunked local write offset overflowed u64".into(),
                                )
                            })?;
                        }
                    }
                    written = next_written;
                }
                Message::Ok { .. } => {
                    if written != length {
                        return Err(BcmrError::InvalidInput(format!(
                            "get_chunked: expected {length} bytes, got {written}"
                        )));
                    }
                    return Ok(());
                }
                Message::Error { message } => return Err(BcmrError::InvalidInput(message)),
                other => {
                    return Err(BcmrError::InvalidInput(format!(
                        "unexpected reply to GetChunked: {other:?}"
                    )))
                }
            }
        }
    }

    async fn put_with_dedup(
        &mut self,
        data: &Path,
        size: u64,
        on_chunk: &(impl Fn(u64) + Sync),
        on_skip: &(impl Fn(u64) + Sync),
    ) -> Result<(), BcmrError> {
        use tokio::io::AsyncSeekExt;
        let (file, snapshot, hashes) = compute_block_hashes(data, size).await?;
        let n_blocks = hashes.len();
        self.send(&Message::HaveBlocks {
            block_size: DEDUP_BLOCK_SIZE as u32,
            hashes,
        })
        .await?;
        let bits = self
            .recv_expect("MissingBlocks", |m| match m {
                Message::MissingBlocks { bits } => Ok(bits),
                other => Err(other),
            })
            .await?;
        validate_missing_blocks(&bits, n_blocks)?;

        // Retain the exact file used for hashing. Seek over cache hits,
        // including whole runs of adjacent blocks, instead of rereading them.
        let mut file = File::from_std(file);
        let mut position = size;
        for idx in 0..n_blocks {
            let offset = idx as u64 * DEDUP_BLOCK_SIZE as u64;
            let length = (size - offset).min(DEDUP_BLOCK_SIZE as u64);
            if (bits[idx / 8] >> (idx % 8)) & 1 == 0 {
                on_skip(length);
                continue;
            }
            if position != offset {
                file.seek(std::io::SeekFrom::Start(offset)).await?;
            }
            let mut block = vec![0u8; length as usize];
            file.read_exact(&mut block).await?;
            let frame = compress::encode_block(self.algo, block)?;
            self.send(&frame).await?;
            on_chunk(length);
            position = offset + length;
        }
        crate::core::io::confirm_upload_source(data, &snapshot).await
    }

    pub(super) fn take_writer(&mut self) -> Result<(BoxedWriter, SendHalf), BcmrError> {
        let writer = self.writer.take().ok_or_else(|| {
            BcmrError::InvalidInput("writer already taken (concurrent op?)".into())
        })?;
        let tx = self.tx.take().ok_or_else(|| {
            BcmrError::InvalidInput("send framing already taken (concurrent op?)".into())
        })?;
        Ok((writer, tx))
    }

    pub(super) async fn reap_writer_task(
        &mut self,
        writer: tokio::task::JoinHandle<Result<(BoxedWriter, SendHalf), BcmrError>>,
        reader_errored: bool,
    ) -> Result<(), BcmrError> {
        if reader_errored {
            writer.abort();
        }
        match writer.await {
            Ok(Ok((writer_back, tx_back))) => {
                self.writer = Some(writer_back);
                self.tx = Some(tx_back);
                Ok(())
            }
            Ok(Err(error @ BcmrError::SourceChanged(_))) => Err(error),
            Ok(Err(_)) if reader_errored => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(join_err) if !join_err.is_cancelled() => Err(BcmrError::InvalidInput(format!(
                "writer task join failed: {join_err}"
            ))),
            Err(_) => Ok(()),
        }
    }

    pub async fn mkdir(&mut self, path: &str) -> Result<(), BcmrError> {
        self.request_one(
            "mkdir",
            &Message::Mkdir {
                path: path.to_owned(),
            },
            |m| match m {
                Message::Ok { .. } => Ok(()),
                other => Err(other),
            },
        )
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn resume_check(&mut self, path: &str) -> Result<(u64, Option<[u8; 32]>), BcmrError> {
        let (size, block_hash) = self
            .request_one(
                "resume",
                &Message::Resume {
                    path: path.to_owned(),
                },
                |m| match m {
                    Message::ResumeResponse { size, block_hash } => Ok((size, block_hash)),
                    other => Err(other),
                },
            )
            .await?;
        let hash = match block_hash {
            Some(h) => Some(decode_hex32(&h)?),
            None => None,
        };
        Ok((size, hash))
    }

    pub async fn close(mut self) -> Result<(), BcmrError> {
        self.writer.take();
        self.transport.wait().await;
        Ok(())
    }

    pub(super) async fn close_in_place(&mut self) -> Result<(), BcmrError> {
        self.writer.take();
        self.transport.wait().await;
        Ok(())
    }
}

fn use_dedup(size: u64) -> bool {
    size >= DEDUP_MIN_FILE_SIZE
        && size.div_ceil(DEDUP_BLOCK_SIZE as u64) <= crate::core::protocol::MAX_DEDUP_BLOCKS as u64
}

fn validate_missing_blocks(bits: &[u8], count: usize) -> Result<(), BcmrError> {
    let used = count % 8;
    if bits.len() != count.div_ceil(8)
        || (used != 0 && bits.last().is_some_and(|byte| byte >> used != 0))
    {
        return Err(BcmrError::InvalidInput(
            "malformed MissingBlocks bitmap".into(),
        ));
    }
    Ok(())
}

async fn compute_block_hashes(
    path: &Path,
    size: u64,
) -> Result<
    (
        std::fs::File,
        crate::core::io::FileFingerprint,
        Vec<[u8; 32]>,
    ),
    BcmrError,
> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<_, BcmrError> {
        use std::io::Read;
        let (mut file, metadata) = crate::core::io::open_regular_source(&path)?;
        if metadata.len() != size {
            return Err(BcmrError::SourceChanged(path));
        }
        let snapshot = crate::core::io::FileFingerprint::from_metadata(&metadata);
        let n_blocks = size.div_ceil(DEDUP_BLOCK_SIZE as u64) as usize;
        let mut hashes = Vec::with_capacity(n_blocks);
        let mut buf = vec![0u8; DEDUP_BLOCK_SIZE];
        let mut remaining = size;
        while remaining > 0 {
            let n = remaining.min(DEDUP_BLOCK_SIZE as u64) as usize;
            file.read_exact(&mut buf[..n])?;
            hashes.push(*blake3::hash(&buf[..n]).as_bytes());
            remaining -= n as u64;
        }
        Ok((file, snapshot, hashes))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_manifests_fall_back_before_allocation() {
        let max = crate::core::protocol::MAX_DEDUP_BLOCKS as u64 * DEDUP_BLOCK_SIZE as u64;
        assert!(use_dedup(max));
        assert!(!use_dedup(max + 1));
        assert!(!use_dedup(u64::MAX));
    }

    #[test]
    fn missing_blocks_requires_exact_coverage() {
        assert!(validate_missing_blocks(&[0xff, 1], 9).is_ok());
        for bits in [&[0xff][..], &[0xff, 2], &[0xff, 1, 0]] {
            assert!(validate_missing_blocks(bits, 9).is_err());
        }
    }
}
