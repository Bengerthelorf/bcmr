use crate::cli::SparseMode;
use crate::core::error::BcmrError;
use crate::core::io as durable_io;
use crate::core::session::{Session, CHECKPOINT_INTERVAL_BLOCKS, COPY_BLOCK_SIZE};
use std::path::Path;
use tokio::io::AsyncWriteExt;
#[cfg(feature = "test-support")]
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

#[cfg(unix)]
use crate::commands::copy::destination_parent;
use crate::commands::copy::{AtomicStaging, CommitPolicy};

pub struct FinalizeParams<'a> {
    pub progress: Option<&'a crate::ui::runner::FileProgress>,
    pub dst: &'a Path,
    pub src: &'a Path,
    pub source_metadata: &'a std::fs::Metadata,
    pub staging: Option<AtomicStaging>,
    pub commit_policy: &'a CommitPolicy,
    pub sync: bool,
    pub preserve: bool,
    pub verify: bool,
    pub inline_src_hash: Option<blake3::Hash>,
    #[cfg(feature = "test-support")]
    pub corrupt_before_verify: bool,
}

pub async fn finalize(
    dst_file: tokio::fs::File,
    mut p: FinalizeParams<'_>,
) -> Result<(), BcmrError> {
    let mut stage_file = dst_file;
    let mut staging = p.staging.take().ok_or_else(|| {
        BcmrError::InvalidInput("atomic finalization requires a staging file".into())
    })?;
    stage_file.flush().await?;
    let actual_len = stage_file.metadata().await?.len();
    if actual_len < p.source_metadata.len() {
        return Err(BcmrError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!(
                "staged copy ended at {actual_len} bytes; source snapshot was {} bytes",
                p.source_metadata.len()
            ),
        )));
    }
    if actual_len > p.source_metadata.len() {
        return Err(BcmrError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "staged copy grew to {actual_len} bytes; source snapshot was {} bytes",
                p.source_metadata.len()
            ),
        )));
    }
    #[cfg(feature = "test-support")]
    if p.corrupt_before_verify {
        // Never reopen an untrusted name, even in a fault-injection build.
        let mut stage = tokio::fs::File::from_std(staging.try_clone_file()?);
        stage.seek(SeekFrom::Start(0)).await?;
        let mut first_byte = [0u8; 1];
        stage.read_exact(&mut first_byte).await?;
        stage.seek(SeekFrom::Start(0)).await?;
        first_byte[0] ^= 0xff;
        stage.write_all(&first_byte).await?;
        stage.sync_data().await?;
    }
    if p.verify {
        let _verification = p
            .progress
            .and_then(crate::ui::runner::FileProgress::verifying);
        super::copy::verify_copy(p.src, p.dst, staging.try_clone_file()?, p.inline_src_hash)
            .await?;
    }
    let preserved_readonly = if p.preserve {
        staging.validate_stage()?;
        super::copy::preserve_staging_attributes(
            p.src,
            &staging.try_clone_file()?,
            p.source_metadata,
        )?
    } else {
        None
    };
    if p.sync {
        durable_io::durable_sync_async(&stage_file).await?;
    }
    drop(stage_file);
    crate::core::interrupt::check()?;

    #[cfg(unix)]
    let parent = p
        .sync
        .then(|| std::fs::File::open(destination_parent(p.dst)))
        .transpose()?;
    super::copy::revalidate_source_snapshot(p.src, p.source_metadata)?;
    staging.commit(p.dst, p.commit_policy, preserved_readonly)?;
    #[cfg(unix)]
    if let Some(directory) = parent {
        tokio::task::spawn_blocking(move || {
            durable_io::durable_sync_directory_handle_strict(&directory)
        })
        .await??;
    }

    Session::remove(p.src, p.dst);
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub struct SessionIntent {
    pub resume: bool,
    pub append: bool,
    pub strict: bool,
}

#[cfg(test)]
impl SessionIntent {
    fn supports_checkpoint(&self) -> bool {
        self.resume && !self.append && !self.strict
    }
}

#[cfg(test)]
pub fn create_session(
    src: &Path,
    dst: &Path,
    file_size: u64,
    start_offset: u64,
    intent: SessionIntent,
    loaded_session: &Option<Session>,
) -> Option<Session> {
    if !intent.supports_checkpoint() {
        return None;
    }

    let src_meta = src.metadata().ok()?;
    let src_mtime = src_meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let src_inode = durable_io::get_inode(src).unwrap_or(0);
    let mut s = Session::new(src, dst, file_size, src_mtime, src_inode);

    if start_offset > 0 {
        if !start_offset.is_multiple_of(COPY_BLOCK_SIZE) {
            return None;
        }
        let loaded = loaded_session.as_ref()?;
        if !loaded.has_valid_resume_structure() {
            return None;
        }
        let keep = usize::try_from(start_offset / COPY_BLOCK_SIZE).ok()?;
        if keep > loaded.block_hashes.len() {
            return None;
        }
        s.block_hashes = loaded.block_hashes[..keep].to_vec();
        s.bytes_written = start_offset;
    }

    Some(s)
}

pub struct StreamingCopyParams {
    pub sparse_mode: SparseMode,
    pub start_offset: u64,
    pub expected_remaining: u64,
    pub need_src_hash: bool,
}

fn persist_checkpoint_with<SyncFn, SaveFn>(
    dst_file: &std::fs::File,
    session: &Session,
    sync_destination: SyncFn,
    save_session: SaveFn,
) -> Result<(), BcmrError>
where
    SyncFn: FnOnce(&std::fs::File) -> std::io::Result<()>,
    SaveFn: FnOnce(&Session) -> std::io::Result<()>,
{
    // Sparse writes may still be represented only by a pending seek. Publish
    // the logical EOF before making this byte range durable and discoverable.
    if dst_file.metadata()?.len() < session.bytes_written {
        dst_file.set_len(session.bytes_written)?;
    }
    sync_destination(dst_file)?;
    save_session(session)?;
    Ok(())
}

fn persist_checkpoint(dst_file: &std::fs::File, session: &Session) -> Result<(), BcmrError> {
    persist_checkpoint_with(dst_file, session, durable_io::durable_sync, Session::save)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sparse_probe(
    metadata: &std::fs::Metadata,
    params: &StreamingCopyParams,
) -> impl FnMut(&mut std::fs::File, u64) -> std::io::Result<u64> {
    use rustix::fs::{seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;

    let end = metadata.len();
    let mut enabled = params.start_offset == 0
        && params.expected_remaining == end
        && !params.need_src_hash
        && !matches!(params.sparse_mode, SparseMode::Never)
        && end >= 8 * 1024 * 1024
        && metadata.blocks().saturating_mul(512) < end - end / 4
        && !crate::core::bandwidth::is_enabled();
    move |file, offset| {
        if !enabled {
            return Ok(0);
        }
        match seek(&*file, SeekFrom::Data(offset)) {
            Ok(next) if (offset..=end).contains(&next) => Ok(next - offset),
            Err(rustix::io::Errno::NXIO) if file.metadata()?.len() == end => Ok(end - offset),
            _ => {
                enabled = false;
                seek(&*file, SeekFrom::Start(offset))?;
                Ok(0)
            }
        }
    }
}

pub(super) fn streaming_copy(
    mut src_file: std::fs::File,
    mut dst_file: std::fs::File,
    metadata: &std::fs::Metadata,
    params: StreamingCopyParams,
    callback: impl Fn(u64) + Send + Sync,
) -> Result<(std::fs::File, Option<blake3::Hash>), BcmrError> {
    use std::io::{Seek, SeekFrom};
    if params.start_offset > 0 {
        src_file.seek(SeekFrom::Start(params.start_offset))?;
        dst_file.seek(SeekFrom::Start(params.start_offset))?;
    }
    #[cfg(target_os = "linux")]
    let source_fd = {
        use std::os::unix::io::AsRawFd;
        src_file.as_raw_fd()
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let probe = sparse_probe(metadata, &params);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let probe = {
        let _ = metadata;
        |_: &mut std::fs::File, _: u64| Ok(0)
    };
    let (_, hash) = streaming_copy_sync_from_reader(
        src_file,
        &mut dst_file,
        None,
        params,
        callback,
        move |source_end| {
            #[cfg(target_os = "linux")]
            unsafe {
                libc::posix_fadvise(
                    source_fd,
                    0,
                    source_end as libc::off_t,
                    libc::POSIX_FADV_DONTNEED,
                );
            }
            #[cfg(not(target_os = "linux"))]
            let _ = source_end;
        },
        probe,
    )?;
    Ok((dst_file, hash))
}

fn streaming_copy_sync_from_reader<R, Progress, ReleaseSource>(
    mut src_file: R,
    dst_file: &mut std::fs::File,
    mut session: Option<Session>,
    params: StreamingCopyParams,
    callback: Progress,
    mut release_source: ReleaseSource,
    mut probe: impl FnMut(&mut R, u64) -> std::io::Result<u64>,
) -> Result<(Option<Session>, Option<blake3::Hash>), BcmrError>
where
    R: std::io::Read,
    Progress: Fn(u64) + Send + Sync,
    ReleaseSource: FnMut(u64),
{
    use std::io::{Seek, SeekFrom as StdSeekFrom, Write};

    const SPARSE_DETECT_SIZE: usize = 4096;
    const CACHE_RELEASE_INTERVAL: u64 = CHECKPOINT_INTERVAL_BLOCKS as u64 * COPY_BLOCK_SIZE;
    let StreamingCopyParams {
        sparse_mode,
        start_offset,
        expected_remaining,
        need_src_hash,
    } = params;

    let capacity = expected_remaining.min(COPY_BLOCK_SIZE) as usize;
    let mut buffer = vec![0u8; capacity.min(crate::core::bandwidth::chunk_size())];
    let mut pending_hole = 0u64;
    let mut src_hasher = need_src_hash.then(blake3::Hasher::new);
    let mut block_hasher = session.as_ref().map(|_| blake3::Hasher::new());
    let mut bytes_in_block = 0u64;
    let mut blocks_since_checkpoint = 0u32;
    let mut bytes_since_cache_release = 0u64;
    let mut source_bytes_read = start_offset;
    let mut remaining = expected_remaining;

    while remaining > 0 {
        let hole = probe(&mut src_file, source_bytes_read)?;
        if hole > 0 {
            pending_hole += hole;
            source_bytes_read += hole;
            remaining -= hole;
            callback(hole);
            continue;
        }
        let read_limit = remaining.min(buffer.len() as u64) as usize;
        let n = src_file.read(&mut buffer[..read_limit])?;
        if n == 0 {
            return Err(BcmrError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("source ended with {remaining} bytes remaining"),
            )));
        }
        remaining -= n as u64;

        if let Some(h) = src_hasher.as_mut() {
            h.update(&buffer[..n]);
        }
        let mut completed_block_hash = None;
        if let Some(h) = block_hasher.as_mut() {
            let mut offset = 0;
            while offset < n {
                let room = (COPY_BLOCK_SIZE - bytes_in_block) as usize;
                let end = (offset + room).min(n);
                h.update(&buffer[offset..end]);
                bytes_in_block += (end - offset) as u64;
                offset = end;
                if bytes_in_block == COPY_BLOCK_SIZE {
                    debug_assert!(
                        completed_block_hash.is_none(),
                        "one bounded read cannot complete multiple checkpoint blocks"
                    );
                    completed_block_hash = Some(*h.finalize().as_bytes());
                    *h = blake3::Hasher::new();
                    bytes_in_block = 0;
                }
            }
        }
        source_bytes_read += n as u64;

        crate::core::bandwidth::acquire_blocking(n);
        match &sparse_mode {
            SparseMode::Never => {
                dst_file.write_all(&buffer[..n])?;
            }
            SparseMode::Always | SparseMode::Auto => {
                let min_block = if matches!(&sparse_mode, SparseMode::Always) {
                    1
                } else {
                    SPARSE_DETECT_SIZE
                };
                // Detection stays at page granularity. Flush contiguous data
                // in one write, including the common all-dense buffer.
                const ZEROS: [u8; SPARSE_DETECT_SIZE] = [0; SPARSE_DETECT_SIZE];
                let mut run_start = 0;
                let mut offset = 0;
                for chunk in buffer[..n].chunks(SPARSE_DETECT_SIZE) {
                    if chunk.len() >= min_block && chunk == &ZEROS[..chunk.len()] {
                        if run_start < offset {
                            dst_file.write_all(&buffer[run_start..offset])?;
                        }
                        pending_hole += chunk.len() as u64;
                        run_start = offset + chunk.len();
                    } else if pending_hole != 0 {
                        dst_file.seek(StdSeekFrom::Current(pending_hole as i64))?;
                        pending_hole = 0;
                    }
                    offset += chunk.len();
                }
                if run_start < n {
                    dst_file.write_all(&buffer[run_start..n])?;
                }
            }
        }

        callback(n as u64);

        if let Some(block_hash) = completed_block_hash {
            if let Some(s) = session.as_mut() {
                s.add_block(block_hash, COPY_BLOCK_SIZE);
            }
            blocks_since_checkpoint += 1;

            if blocks_since_checkpoint >= CHECKPOINT_INTERVAL_BLOCKS {
                if let Some(ref s) = session {
                    persist_checkpoint(dst_file, s)?;
                }
                blocks_since_checkpoint = 0;
            }
        }

        bytes_since_cache_release += n as u64;
        if bytes_since_cache_release >= CACHE_RELEASE_INTERVAL {
            bytes_since_cache_release %= CACHE_RELEASE_INTERVAL;
            release_source(source_bytes_read);

            #[cfg(target_os = "linux")]
            {
                use std::os::unix::io::AsRawFd;
                let dst_end = dst_file.stream_position().unwrap_or(0) as libc::off_t;
                unsafe {
                    libc::posix_fadvise(
                        dst_file.as_raw_fd(),
                        0,
                        dst_end,
                        libc::POSIX_FADV_DONTNEED,
                    );
                }
            }
        }
    }

    if bytes_in_block > 0 {
        if let (Some(h), Some(s)) = (block_hasher, session.as_mut()) {
            let block_hash = h.finalize();
            s.add_block(*block_hash.as_bytes(), bytes_in_block);
        }
    }

    if pending_hole > 0 {
        let current_pos = dst_file.stream_position()?;
        dst_file.set_len(current_pos + pending_hole)?;
    }

    let final_hash = src_hasher.map(|h| h.finalize());
    if start_offset == 0 {
        if let (Some(ref mut s), Some(h)) = (session.as_mut(), final_hash.as_ref()) {
            s.set_src_hash(*h.as_bytes());
        }
    }
    if let Some(ref s) = session {
        persist_checkpoint(dst_file, s)?;
    }

    Ok((session, if start_offset == 0 { final_hash } else { None }))
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::io::{self, Cursor, Read};

    struct SegmentedReader {
        inner: Cursor<Vec<u8>>,
        segments: VecDeque<usize>,
    }

    impl SegmentedReader {
        fn new(bytes: Vec<u8>, segments: impl IntoIterator<Item = usize>) -> Self {
            Self {
                inner: Cursor::new(bytes),
                segments: segments.into_iter().collect(),
            }
        }
    }

    impl Read for SegmentedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let limit = self
                .segments
                .pop_front()
                .unwrap_or(buf.len())
                .min(buf.len());
            Read::read(&mut self.inner, &mut buf[..limit])
        }
    }

    #[test]
    fn segmented_reads_hash_exact_checkpoint_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.bin");
        let dst = dir.path().join("destination.bin");
        let block = COPY_BLOCK_SIZE as usize;
        let bytes: Vec<u8> = (0..block * 6 / 4)
            .map(|index| (index.wrapping_mul(31) % 251) as u8)
            .collect();
        let expected_first = *blake3::hash(&bytes[..block]).as_bytes();
        let expected_tail = *blake3::hash(&bytes[block..]).as_bytes();
        let reader = SegmentedReader::new(bytes.clone(), [block / 2, block]);
        let mut destination = std::fs::File::create(&dst).unwrap();
        let session = Session::new(&src, &dst, bytes.len() as u64, 0, 0);

        let (session, _) = streaming_copy_sync_from_reader(
            reader,
            &mut destination,
            Some(session),
            StreamingCopyParams {
                sparse_mode: SparseMode::Never,
                start_offset: 0,
                expected_remaining: bytes.len() as u64,
                need_src_hash: false,
            },
            |_| {},
            |_| {},
            |_, _| Ok(0),
        )
        .unwrap();
        let session = session.unwrap();

        assert_eq!(session.bytes_written, bytes.len() as u64);
        assert_eq!(session.block_hashes, vec![expected_first, expected_tail]);
        let copied = std::fs::read(&dst).unwrap();
        assert_eq!(copied.len(), bytes.len());
        assert_eq!(blake3::hash(&copied), blake3::hash(&bytes));
    }

    #[test]
    fn checkpoint_after_a_crossing_read_does_not_truncate_written_ahead_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.bin");
        let dst = dir.path().join("destination.bin");
        let block = COPY_BLOCK_SIZE as usize;
        let total = 15 * block + block / 2 + block;
        let bytes: Vec<u8> = (0..total)
            .map(|index| (index.wrapping_mul(17).wrapping_add(13) % 251) as u8)
            .collect();
        let expected_hashes: Vec<[u8; 32]> = bytes
            .chunks(block)
            .map(|chunk| *blake3::hash(chunk).as_bytes())
            .collect();
        let mut segments = vec![block; 15];
        segments.extend([block / 2, block]);
        let reader = SegmentedReader::new(bytes.clone(), segments);
        let mut destination = std::fs::File::create(&dst).unwrap();
        let session = Session::new(&src, &dst, bytes.len() as u64, 0, 0);

        let (session, _) = streaming_copy_sync_from_reader(
            reader,
            &mut destination,
            Some(session),
            StreamingCopyParams {
                sparse_mode: SparseMode::Never,
                start_offset: 0,
                expected_remaining: bytes.len() as u64,
                need_src_hash: false,
            },
            |_| {},
            |_| {},
            |_, _| Ok(0),
        )
        .unwrap();
        let session = session.unwrap();

        assert_eq!(session.bytes_written, bytes.len() as u64);
        assert_eq!(session.block_hashes, expected_hashes);
        let copied = std::fs::read(&dst).unwrap();
        assert_eq!(copied.len(), bytes.len());
        assert_eq!(blake3::hash(&copied), blake3::hash(&bytes));
    }

    #[test]
    fn sparse_runs_across_short_reads_preserve_content_length_and_hash() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("sparse");
        for mode in [SparseMode::Auto, SparseMode::Always, SparseMode::Never] {
            let mut bytes = vec![0u8; 20 * 4096 + 47];
            for page in [1, 2, 3, 7, 9, 10, 13, 14] {
                bytes[page * 4096..(page + 1) * 4096].fill(page as u8);
            }
            bytes[12 * 4096 - 1] = 0x80;
            let expected = blake3::hash(&bytes);
            let (_, hash) = streaming_copy_sync_from_reader(
                SegmentedReader::new(
                    bytes.clone(),
                    vec![5 * 4096, 2 * 4096, 123, 7 * 4096, 6 * 4096 - 76],
                ),
                &mut std::fs::File::create(&dst).unwrap(),
                None,
                StreamingCopyParams {
                    sparse_mode: mode,
                    start_offset: 0,
                    expected_remaining: bytes.len() as u64,
                    need_src_hash: true,
                },
                |_| {},
                |_| {},
                |_, _| Ok(0),
            )
            .unwrap();
            assert_eq!(hash, Some(expected));
            assert_eq!(std::fs::read(&dst).unwrap(), bytes);
        }
    }

    #[test]
    fn streaming_reader_rejects_eof_before_the_snapshot_length() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("destination.bin");
        let mut destination = std::fs::File::create(&dst).unwrap();
        let bytes = b"short source".to_vec();
        let reader = SegmentedReader::new(bytes.clone(), [3, 2, 7]);

        let error = streaming_copy_sync_from_reader(
            reader,
            &mut destination,
            None,
            StreamingCopyParams {
                sparse_mode: SparseMode::Never,
                start_offset: 0,
                expected_remaining: bytes.len() as u64 + 1,
                need_src_hash: false,
            },
            |_| {},
            |_| {},
            |_, _| Ok(0),
        )
        .unwrap_err();

        assert!(
            matches!(error, BcmrError::Io(ref error) if error.kind() == io::ErrorKind::UnexpectedEof)
        );
    }

    #[test]
    fn streaming_reader_does_not_copy_bytes_beyond_the_snapshot_length() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("destination.bin");
        let mut destination = std::fs::File::create(&dst).unwrap();
        let snapshot = b"snapshot";
        let mut grown = snapshot.to_vec();
        grown.extend_from_slice(b"-later-growth");
        let reader = SegmentedReader::new(grown, [64]);

        streaming_copy_sync_from_reader(
            reader,
            &mut destination,
            None,
            StreamingCopyParams {
                sparse_mode: SparseMode::Never,
                start_offset: 0,
                expected_remaining: snapshot.len() as u64,
                need_src_hash: false,
            },
            |_| {},
            |_| {},
            |_, _| Ok(0),
        )
        .unwrap();

        assert_eq!(std::fs::read(&dst).unwrap(), snapshot);
    }

    #[test]
    fn cache_release_without_session_obeys_the_production_interval() {
        let interval = u64::from(CHECKPOINT_INTERVAL_BLOCKS) * COPY_BLOCK_SIZE;
        let exact_releases = RefCell::new(Vec::new());

        streaming_copy_sync_from_reader(
            std::io::repeat(0).take(interval),
            &mut tempfile::tempfile().unwrap(),
            None,
            StreamingCopyParams {
                sparse_mode: SparseMode::Always,
                start_offset: 0,
                expected_remaining: interval,
                need_src_hash: false,
            },
            |_| {},
            |source_end| exact_releases.borrow_mut().push(source_end),
            |_, _| Ok(0),
        )
        .unwrap();

        assert_eq!(
            exact_releases.into_inner(),
            vec![interval],
            "ordinary streaming must release cache at the production interval"
        );

        let below_releases = RefCell::new(Vec::new());
        streaming_copy_sync_from_reader(
            std::io::repeat(0).take(interval - 1),
            &mut tempfile::tempfile().unwrap(),
            None,
            StreamingCopyParams {
                sparse_mode: SparseMode::Always,
                start_offset: 0,
                expected_remaining: interval - 1,
                need_src_hash: false,
            },
            |_| {},
            |source_end| below_releases.borrow_mut().push(source_end),
            |_, _| Ok(0),
        )
        .unwrap();

        assert!(
            below_releases.into_inner().is_empty(),
            "ordinary streaming must not release cache before the interval"
        );
    }

    #[test]
    fn checkpoint_materializes_and_syncs_before_publish_and_propagates_failures() {
        let destination = tempfile::tempfile().unwrap();
        let mut session = Session::new(Path::new("/source"), Path::new("/destination"), 4096, 0, 0);
        session.add_block([0; 32], 4096);
        let events = RefCell::new(Vec::new());

        let publish_error = persist_checkpoint_with(
            &destination,
            &session,
            |file| {
                assert_eq!(
                    file.metadata().unwrap().len(),
                    session.bytes_written,
                    "a pending sparse hole must have a logical EOF before sync"
                );
                events.borrow_mut().push("sync");
                Ok(())
            },
            |_| {
                assert_eq!(events.borrow().as_slice(), ["sync"]);
                events.borrow_mut().push("save");
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected session publish failure",
                ))
            },
        )
        .expect_err("session save failures must reach the copy caller");
        assert!(matches!(publish_error, BcmrError::Io(_)));
        assert_eq!(events.borrow().as_slice(), ["sync", "save"]);

        let save_called = Cell::new(false);
        let sync_error = persist_checkpoint_with(
            &destination,
            &session,
            |_| Err(io::Error::other("injected destination sync failure")),
            |_| {
                save_called.set(true);
                Ok(())
            },
        )
        .expect_err("destination sync failures must reach the copy caller");
        assert!(matches!(sync_error, BcmrError::Io(_)));
        assert!(
            !save_called.get(),
            "a session must not publish after destination sync fails"
        );

        let written_ahead = session.bytes_written + 123;
        destination.set_len(written_ahead).unwrap();
        persist_checkpoint_with(&destination, &session, |_| Ok(()), |_| Ok(())).unwrap();
        assert_eq!(
            destination.metadata().unwrap().len(),
            written_ahead,
            "publishing an older block boundary must not truncate bytes already written ahead"
        );
    }

    #[test]
    fn session_is_not_created_for_an_unproved_nonzero_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        let dst = dir.path().join("destination");
        std::fs::write(&src, b"complete source").unwrap();

        let session = create_session(
            &src,
            &dst,
            src.metadata().unwrap().len(),
            8,
            SessionIntent {
                resume: false,
                append: true,
                strict: false,
            },
            &None,
        );

        assert!(
            session.is_none(),
            "checkpoint bytes are absolute; an unhashed destination prefix cannot be published"
        );
    }

    #[tokio::test]
    async fn atomic_finalize_rejects_a_stage_shorter_than_the_source_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        let dst = dir.path().join("destination");
        std::fs::write(&src, b"source snapshot").unwrap();
        std::fs::write(&dst, b"old destination").unwrap();
        let staging = crate::commands::copy::create_staging(&dst).unwrap();
        let stage_path = staging.path().to_path_buf();
        std::fs::write(&stage_path, b"short").unwrap();
        let stage_file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&stage_path)
            .await
            .unwrap();
        let commit_policy = CommitPolicy::ReplaceAny;

        let result = finalize(
            stage_file,
            FinalizeParams {
                progress: None,
                dst: &dst,
                src: &src,
                source_metadata: &src.metadata().unwrap(),
                staging: Some(staging),
                commit_policy: &commit_policy,
                sync: false,
                preserve: false,
                verify: false,
                inline_src_hash: None,
                #[cfg(feature = "test-support")]
                corrupt_before_verify: false,
            },
        )
        .await;

        assert!(
            matches!(result, Err(BcmrError::Io(ref error)) if error.kind() == io::ErrorKind::UnexpectedEof),
            "short stages must fail before commit: {result:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"old destination");
        assert!(
            !stage_path.exists(),
            "failed finalization must clean its stage"
        );
    }

    #[tokio::test]
    async fn atomic_finalize_rejects_a_stage_longer_than_the_source_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        let dst = dir.path().join("destination");
        std::fs::write(&src, b"source snapshot").unwrap();
        std::fs::write(&dst, b"old destination").unwrap();
        let staging = crate::commands::copy::create_staging(&dst).unwrap();
        let stage_path = staging.path().to_path_buf();
        std::fs::write(&stage_path, b"source snapshot plus later growth").unwrap();
        let stage_file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&stage_path)
            .await
            .unwrap();
        let commit_policy = CommitPolicy::ReplaceAny;

        let result = finalize(
            stage_file,
            FinalizeParams {
                progress: None,
                dst: &dst,
                src: &src,
                source_metadata: &src.metadata().unwrap(),
                staging: Some(staging),
                commit_policy: &commit_policy,
                sync: false,
                preserve: false,
                verify: false,
                inline_src_hash: None,
                #[cfg(feature = "test-support")]
                corrupt_before_verify: false,
            },
        )
        .await;

        assert!(
            matches!(result, Err(BcmrError::Io(ref error)) if error.kind() == io::ErrorKind::InvalidData),
            "oversized stages must fail before commit: {result:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"old destination");
        assert!(
            !stage_path.exists(),
            "failed finalization must clean its stage"
        );
    }
}
