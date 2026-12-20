use std::path::Path;

use crate::core::atomic_file::AtomicFile;
use crate::core::compress;
use crate::core::error::BcmrError;
use crate::core::framing::SendHalf;
use crate::core::protocol::Message;

use super::{
    decode_hex32, write_file_data_frames, BoxedWriter, DownloadEvent, FileTransfer, ServeClient,
    UploadEvent,
};

// Dropping a JoinHandle detaches its task. On cancellation or failure of
// another connection in a pool, stop sending new PUT/GET requests as well.
struct AbortWriter(tokio::task::AbortHandle);

impl Drop for AbortWriter {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ServeClient {
    #[allow(dead_code)]
    pub async fn pipelined_put_files<FChunk, FComplete>(
        &mut self,
        files: Vec<FileTransfer>,
        overwrite: bool,
        on_chunk: FChunk,
        on_complete: FComplete,
    ) -> Result<Vec<[u8; 32]>, BcmrError>
    where
        FChunk: Fn(u64) + Send + Sync + 'static,
        FComplete: FnMut(usize, &Path, u64),
    {
        self.put_observed(
            files,
            overwrite,
            move |_, _, event| {
                if let UploadEvent::Chunk(delta) = event {
                    on_chunk(delta);
                }
            },
            on_complete,
        )
        .await
    }

    pub(super) async fn put_observed(
        &mut self,
        files: Vec<FileTransfer>,
        overwrite: bool,
        observe: impl Fn(&Path, u64, UploadEvent) + Send + Sync + 'static,
        on_complete: impl FnMut(usize, &Path, u64),
    ) -> Result<Vec<[u8; 32]>, BcmrError> {
        let result = self
            .pipelined_put_files_imp(files, overwrite, observe, on_complete)
            .await;
        self.poisoned |= result.is_err();
        result
    }

    async fn pipelined_put_files_imp(
        &mut self,
        mut files: Vec<FileTransfer>,
        overwrite: bool,
        observe: impl Fn(&Path, u64, UploadEvent) + Send + Sync + 'static,
        mut on_complete: impl FnMut(usize, &Path, u64),
    ) -> Result<Vec<[u8; 32]>, BcmrError> {
        let n = files.len();
        if n == 0 {
            return Ok(Vec::new());
        }

        self.normalize_transfer_paths(&mut files).await?;
        let (mut wire, mut tx) = self.take_writer()?;
        let algo = self.algo;
        let progress: Vec<(std::path::PathBuf, u64)> =
            files.iter().map(|f| (f.local.clone(), f.size)).collect();

        let writer_task: tokio::task::JoinHandle<Result<(BoxedWriter, SendHalf), BcmrError>> =
            tokio::spawn(async move {
                for ft in files {
                    tx.write_message(
                        &mut wire,
                        &Message::Put {
                            path: ft.remote,
                            size: ft.size,
                            offset: 0,
                            overwrite,
                        },
                    )
                    .await?;
                    observe(&ft.local, ft.size, UploadEvent::Started);
                    write_file_data_frames(
                        &mut wire,
                        &mut tx,
                        &ft.local,
                        0..ft.size,
                        algo,
                        &|delta| observe(&ft.local, ft.size, UploadEvent::Chunk(delta)),
                    )
                    .await?;
                    tx.write_message(&mut wire, &Message::Done).await?;
                    observe(&ft.local, ft.size, UploadEvent::Sent);
                }
                Ok((wire, tx))
            });
        let _abort = AbortWriter(writer_task.abort_handle());

        let mut hashes: Vec<[u8; 32]> = Vec::with_capacity(n);
        let mut recv_err: Option<BcmrError> = None;
        for (i, (path, size)) in progress.iter().enumerate() {
            match self.recv().await {
                Ok(Message::Ok { hash: Some(h) }) => match decode_hex32(&h) {
                    Ok(arr) => {
                        on_complete(i, path, *size);
                        hashes.push(arr);
                    }
                    Err(e) => {
                        recv_err = Some(e);
                        break;
                    }
                },
                Ok(Message::Ok { hash: None }) => {
                    recv_err = Some(BcmrError::InvalidInput("put response missing hash".into()));
                    break;
                }
                Ok(Message::Error { message }) => {
                    recv_err = Some(BcmrError::InvalidInput(message));
                    break;
                }
                Ok(other) => {
                    recv_err = Some(BcmrError::InvalidInput(format!(
                        "unexpected put response: {other:?}"
                    )));
                    break;
                }
                Err(e) => {
                    recv_err = Some(e);
                    break;
                }
            }
        }

        self.reap_writer_task(writer_task, recv_err.is_some())
            .await?;

        if let Some(e) = recv_err {
            return Err(e);
        }
        Ok(hashes)
    }

    // Retain the original public API for library callers and integration tests.
    #[allow(dead_code)]
    pub async fn pipelined_get_files<FStart, FChunk>(
        &mut self,
        files: Vec<FileTransfer>,
        sync_after_each: bool,
        verify_before_publish: bool,
        on_file_start: FStart,
        on_chunk: FChunk,
    ) -> Result<(), BcmrError>
    where
        FStart: FnMut(usize, &Path, u64),
        FChunk: FnMut(u64),
    {
        self.pipelined_get_files_with_overwrite(
            files,
            sync_after_each,
            verify_before_publish,
            true,
            on_file_start,
            on_chunk,
        )
        .await
    }

    pub async fn pipelined_get_files_with_overwrite<FStart, FChunk>(
        &mut self,
        files: Vec<FileTransfer>,
        sync_after_each: bool,
        verify_before_publish: bool,
        overwrite: bool,
        mut on_file_start: FStart,
        mut on_chunk: FChunk,
    ) -> Result<(), BcmrError>
    where
        FStart: FnMut(usize, &Path, u64),
        FChunk: FnMut(u64),
    {
        self.get_observed(
            files,
            sync_after_each,
            verify_before_publish,
            overwrite,
            1,
            |index, path, size, event| match event {
                DownloadEvent::Started => on_file_start(index, path, size),
                DownloadEvent::Chunk { delta, .. } => on_chunk(delta),
                DownloadEvent::Verifying | DownloadEvent::Published => {}
            },
        )
        .await
    }

    pub(super) async fn get_observed(
        &mut self,
        files: Vec<FileTransfer>,
        sync_after_each: bool,
        verify_before_publish: bool,
        overwrite: bool,
        workers: usize,
        observe: impl FnMut(usize, &Path, u64, DownloadEvent),
    ) -> Result<(), BcmrError> {
        let result = self
            .pipelined_get_files_imp(
                files,
                sync_after_each,
                verify_before_publish,
                overwrite,
                workers,
                observe,
            )
            .await;
        self.poisoned |= result.is_err();
        result
    }

    async fn pipelined_get_files_imp(
        &mut self,
        mut files: Vec<FileTransfer>,
        sync_after_each: bool,
        verify_before_publish: bool,
        overwrite: bool,
        workers: usize,
        mut observe: impl FnMut(usize, &Path, u64, DownloadEvent),
    ) -> Result<(), BcmrError> {
        if files.is_empty() {
            return Ok(());
        }
        self.normalize_transfer_paths(&mut files).await?;
        let mut first = 0;
        while first < files.len() {
            let count = if verify_before_publish {
                verification_batch(&files[first..], workers)
            } else {
                files.len()
            };
            let batch = &files[first..first + count];
            let mut pending = Vec::new();
            let writer = self.queue_reads(batch, ReadRequest::Data)?;
            let _abort = AbortWriter(writer.abort_handle());
            let received = async {
                for (index, file) in batch.iter().enumerate() {
                    let mut notify = |event| observe(first + index, &file.local, file.size, event);
                    let (stage, hash) = self
                        .receive_file(file, sync_after_each, overwrite, &mut notify)
                        .await?;
                    if verify_before_publish {
                        let hash = hash.ok_or_else(|| {
                            BcmrError::InvalidInput(format!(
                                "verified GET response omitted the streaming hash for {}",
                                file.local.display()
                            ))
                        })?;
                        pending.push((stage, decode_hex32(&hash)?));
                    } else {
                        publish_download(stage, file, sync_after_each)?;
                        notify(DownloadEvent::Published);
                    }
                }
                Ok::<_, BcmrError>(())
            }
            .await;
            self.reap_writer_task(writer, received.is_err()).await?;
            received?;

            if !pending.is_empty() {
                let writer = self.queue_reads(batch, ReadRequest::Hash)?;
                let _abort = AbortWriter(writer.abort_handle());
                let verified = async {
                    for (index, (stage, streamed)) in pending.into_iter().enumerate() {
                        let file = &batch[index];
                        let mut notify =
                            |event| observe(first + index, &file.local, file.size, event);
                        notify(DownloadEvent::Verifying);
                        let handle = stage.try_clone_file()?;
                        let (remote, local) = tokio::join!(
                            self.recv_expect("hash", |message| match message {
                                Message::HashResponse { hash } => Ok(hash),
                                other => Err(other),
                            }),
                            tokio::task::spawn_blocking(move || {
                                crate::core::checksum::calculate_hash_file(handle)
                            })
                        );
                        if decode_hex32(&local??)? != streamed {
                            return Err(BcmrError::VerificationError(file.local.clone()));
                        }
                        if decode_hex32(&remote?)? != streamed {
                            return Err(BcmrError::SourceChanged(file.remote.clone().into()));
                        }
                        publish_download(stage, file, sync_after_each)?;
                        notify(DownloadEvent::Published);
                    }
                    Ok::<_, BcmrError>(())
                }
                .await;
                self.reap_writer_task(writer, verified.is_err()).await?;
                verified?;
            }
            first += count;
        }
        Ok(())
    }

    fn queue_reads(
        &mut self,
        files: &[FileTransfer],
        request: ReadRequest,
    ) -> Result<WriterTask, BcmrError> {
        let (mut wire, mut tx) = self.take_writer()?;
        let paths: Vec<_> = files.iter().map(|file| file.remote.clone()).collect();
        Ok(tokio::spawn(async move {
            for path in paths {
                let message = match request {
                    ReadRequest::Data => Message::Get { path, offset: 0 },
                    ReadRequest::Hash => Message::Hash {
                        path,
                        offset: 0,
                        limit: None,
                    },
                };
                tx.write_message(&mut wire, &message).await?;
            }
            Ok((wire, tx))
        }))
    }

    async fn receive_file(
        &mut self,
        file: &FileTransfer,
        sync: bool,
        overwrite: bool,
        notify: &mut impl FnMut(DownloadEvent),
    ) -> Result<(AtomicFile, Option<String>), BcmrError> {
        use std::io::Write;
        if let Some(parent) = file.local.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                if sync {
                    crate::core::io::create_dir_all_durable_async(parent).await?;
                } else {
                    tokio::fs::create_dir_all(parent).await?;
                }
            }
        }
        let stage = if overwrite {
            AtomicFile::new(&file.local)?
        } else {
            AtomicFile::new_no_replace(&file.local)?
        };
        let mut destination = stage.try_clone_file()?;
        notify(DownloadEvent::Started);
        let mut received = 0;
        loop {
            match self.recv().await? {
                message @ (Message::Data { .. } | Message::DataCompressed { .. }) => {
                    let decoded = compress::decode_data_block(message).map_err(|error| {
                        BcmrError::InvalidInput(format!("decode block: {error}"))
                    })?;
                    let next = crate::core::protocol::checked_transfer_total(
                        received,
                        decoded.len(),
                        file.size,
                    )
                    .map_err(|error| {
                        BcmrError::InvalidInput(format!(
                            "server data exceeds declared size for {}: {error}",
                            file.local.display(),
                        ))
                    })?;
                    for chunk in decoded.chunks(crate::core::bandwidth::chunk_size()) {
                        crate::core::bandwidth::acquire(chunk.len()).await;
                        destination.write_all(chunk)?;
                        let delta = chunk.len() as u64;
                        received += delta;
                        notify(DownloadEvent::Chunk {
                            delta,
                            position: received,
                        });
                    }
                    debug_assert_eq!(received, next);
                }
                Message::Ok { hash } => {
                    if received != file.size {
                        return Err(BcmrError::unexpected_eof(format!(
                            "short read: got {received} bytes, declared {} for {}",
                            file.size,
                            file.local.display()
                        )));
                    }
                    return Ok((stage, hash));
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
}

type WriterTask = tokio::task::JoinHandle<Result<(BoxedWriter, SendHalf), BcmrError>>;

enum ReadRequest {
    Data,
    Hash,
}

fn verification_batch(files: &[FileTransfer], workers: usize) -> usize {
    if crate::core::bandwidth::is_enabled() {
        return 1;
    }
    let mut budget: u64 = 4 * 1024 * 1024;
    let stages = (32 / workers.max(1)).clamp(1, 8);
    let mut count = 0;
    for file in files.iter().take(stages) {
        let Some(remaining) = budget.checked_sub(file.size) else {
            break;
        };
        budget = remaining;
        count += 1;
    }
    count.max(1)
}

fn publish_download(stage: AtomicFile, file: &FileTransfer, sync: bool) -> Result<(), BcmrError> {
    crate::core::interrupt::check()?;
    if let Some(metadata) = file.metadata {
        stage.commit_with_metadata(sync, metadata)
    } else {
        stage.commit(sync)
    }
}
