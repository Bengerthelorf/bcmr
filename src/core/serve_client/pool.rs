use std::path::Path;

use crate::core::atomic_file::AtomicFile;
use crate::core::error::BcmrError;
use crate::core::protocol::Message;

use super::{DownloadEvent, FileTransfer, ServeClient, UploadEvent};

pub struct ServeClientPool {
    clients: Vec<ServeClient>,
}

enum StripeHash {
    Return,
    Verify,
    Skip,
}

impl ServeClientPool {
    async fn build<F, Fut>(n: usize, mut connector: F) -> Result<Self, BcmrError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<ServeClient, BcmrError>>,
    {
        Self::validate_size(n)?;
        let futures: Vec<_> = (0..n).map(|_| connector()).collect();
        let clients = futures::future::try_join_all(futures).await?;
        Ok(Self { clients })
    }

    fn validate_size(n: usize) -> Result<(), BcmrError> {
        if !(1..=crate::core::MAX_PARALLELISM).contains(&n) {
            return Err(BcmrError::InvalidInput(format!(
                "pool size must be >= 1 and <= {}",
                crate::core::MAX_PARALLELISM
            )));
        }
        Ok(())
    }

    /// Only for CLI preflight. Keep successful sessions if the peer has a
    /// connection limit. Never retry a request that could have written data.
    #[allow(dead_code)]
    pub(crate) async fn connect_available(
        target: &str,
        caps: u8,
        n: usize,
        direct: bool,
    ) -> Result<Self, BcmrError> {
        Self::validate_size(n)?;
        let attempts = (0..n).map(|_| async {
            if direct {
                ServeClient::connect_direct_with_caps(target, caps).await
            } else {
                ServeClient::connect_with_caps(target, caps).await
            }
        });
        let mut clients = Vec::with_capacity(n);
        let mut last_failure = None;
        for attempt in futures::future::join_all(attempts).await {
            match attempt {
                Ok(client) => clients.push(client),
                Err(error) if error.prohibits_fallback() => return Err(error),
                Err(error) => last_failure = Some(error),
            }
        }
        if clients.is_empty() {
            return Err(last_failure.expect("a nonempty pool was requested"));
        }
        Ok(Self { clients })
    }

    #[allow(dead_code)] // Public library API. The CLI uses the progress-aware or adaptive variant.
    pub async fn connect_with_caps(
        ssh_target: &str,
        caps: u8,
        n: usize,
    ) -> Result<Self, BcmrError> {
        Self::build(n, || ServeClient::connect_with_caps(ssh_target, caps)).await
    }

    #[allow(dead_code)] // Public library API. The CLI uses the progress-aware or adaptive variant.
    pub async fn connect_direct_with_caps(
        ssh_target: &str,
        caps: u8,
        n: usize,
    ) -> Result<Self, BcmrError> {
        Self::build(n, || {
            ServeClient::connect_direct_with_caps(ssh_target, caps)
        })
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn connect_direct_local(n: usize) -> Result<Self, BcmrError> {
        Self::build(n, ServeClient::connect_direct_local).await
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn connect_local(n: usize) -> Result<Self, BcmrError> {
        Self::build(n, ServeClient::connect_local).await
    }

    /// Aim for at least 16 MiB per SSH-negotiated direct connection.
    /// Kept separate from the public explicit-range API.
    pub(crate) fn stripe_limit(size: u64) -> usize {
        (size / (16 * 1024 * 1024)).clamp(1, crate::core::MAX_PARALLELISM as u64) as usize
    }

    pub fn len(&self) -> usize {
        self.clients.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    #[allow(dead_code)] // Used by the command binary's verified staging batches.
    pub(crate) fn members_mut(&mut self) -> &mut [ServeClient] {
        &mut self.clients
    }

    pub fn first_mut(&mut self) -> &mut ServeClient {
        &mut self.clients[0]
    }

    pub fn supports_sync(&self) -> bool {
        !self.clients.is_empty() && self.clients.iter().all(ServeClient::supports_sync)
    }

    pub async fn mkdir(&mut self, path: &str) -> Result<(), BcmrError> {
        self.clients[0].mkdir(path).await
    }

    #[allow(dead_code)]
    pub async fn pipelined_put_files_striped<FChunk, FComplete>(
        &mut self,
        files: Vec<FileTransfer>,
        overwrite: bool,
        on_chunk: FChunk,
        on_complete: FComplete,
    ) -> Result<Vec<[u8; 32]>, BcmrError>
    where
        FChunk: Fn(u64) + Send + Sync + Clone + 'static,
        FComplete: Fn(usize, &Path, u64) + Send + Sync + Clone + 'static,
    {
        self.put_files_observed(
            files,
            overwrite,
            move |_, _, _, event| {
                if let UploadEvent::Chunk(delta) = event {
                    on_chunk(delta);
                }
            },
            on_complete,
        )
        .await
    }

    pub(crate) async fn put_files_observed(
        &mut self,
        files: Vec<FileTransfer>,
        overwrite: bool,
        observe: impl Fn(usize, &Path, u64, UploadEvent) + Send + Sync + Clone + 'static,
        on_complete: impl Fn(usize, &Path, u64) + Send + Sync + Clone,
    ) -> Result<Vec<[u8; 32]>, BcmrError> {
        let n_files = files.len();
        if n_files == 0 {
            return Ok(Vec::new());
        }
        let n_clients = self.clients.len().min(n_files);

        let buckets = balanced_transfer_buckets(files, n_clients);

        let futs = self
            .clients
            .iter_mut()
            .take(n_clients)
            .zip(buckets)
            .enumerate()
            .map(|(slot, (client, (indices, bucket_files)))| {
                let observe = observe.clone();
                let on_complete = on_complete.clone();
                async move {
                    let hashes = client
                        .put_observed(
                            bucket_files,
                            overwrite,
                            move |path, size, event| observe(slot, path, size, event),
                            |local_idx, path, size| on_complete(indices[local_idx], path, size),
                        )
                        .await?;
                    Ok::<(Vec<usize>, Vec<[u8; 32]>), BcmrError>((indices, hashes))
                }
            });

        let results = futures::future::try_join_all(futs).await?;

        let mut out: Vec<Option<[u8; 32]>> = (0..n_files).map(|_| None).collect();
        for (indices, hashes) in results {
            for (idx, hash) in indices.into_iter().zip(hashes) {
                out[idx] = Some(hash);
            }
        }
        Ok(out
            .into_iter()
            .map(|h| h.expect("every slot filled"))
            .collect())
    }

    // Retain the original public API for library callers and integration tests.
    #[allow(dead_code)]
    pub async fn pipelined_get_files_striped<FStart, FChunk>(
        &mut self,
        files: Vec<FileTransfer>,
        sync_after_each: bool,
        verify_before_publish: bool,
        on_file_start: FStart,
        on_chunk: FChunk,
    ) -> Result<(), BcmrError>
    where
        FStart: Fn(usize, &Path, u64) + Send + Sync + Clone + 'static,
        FChunk: Fn(u64) + Send + Sync + Clone + 'static,
    {
        self.pipelined_get_files_striped_with_overwrite(
            files,
            sync_after_each,
            verify_before_publish,
            true,
            on_file_start,
            on_chunk,
        )
        .await
    }

    pub async fn pipelined_get_files_striped_with_overwrite<FStart, FChunk>(
        &mut self,
        files: Vec<FileTransfer>,
        sync_after_each: bool,
        verify_before_publish: bool,
        overwrite: bool,
        on_file_start: FStart,
        on_chunk: FChunk,
    ) -> Result<(), BcmrError>
    where
        FStart: Fn(usize, &Path, u64) + Send + Sync + Clone + 'static,
        FChunk: Fn(u64) + Send + Sync + Clone + 'static,
    {
        self.get_files_observed(
            files,
            sync_after_each,
            verify_before_publish,
            overwrite,
            move |_, index, path, size, event| match event {
                DownloadEvent::Started => on_file_start(index, path, size),
                DownloadEvent::Chunk { delta, position } => {
                    debug_assert!(position <= size);
                    on_chunk(delta);
                }
                DownloadEvent::Verifying | DownloadEvent::Published => {}
            },
        )
        .await
    }

    pub(crate) async fn get_files_observed(
        &mut self,
        files: Vec<FileTransfer>,
        sync_after_each: bool,
        verify_before_publish: bool,
        overwrite: bool,
        observe: impl Fn(usize, usize, &Path, u64, DownloadEvent) + Sync,
    ) -> Result<(), BcmrError> {
        if files.is_empty() {
            return Ok(());
        }
        let n = self.clients.len().min(files.len());
        let buckets = balanced_transfer_buckets(files, n);
        let futs = self.clients.iter_mut().zip(buckets).enumerate().map(
            |(slot, (client, (indices, files)))| {
                let observe = &observe;
                client.get_observed(
                    files,
                    sync_after_each,
                    verify_before_publish,
                    overwrite,
                    n,
                    move |local_idx, path, size, event| {
                        observe(slot, indices[local_idx], path, size, event)
                    },
                )
            },
        );
        futures::future::try_join_all(futs).await?;
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn striped_put_file(
        &mut self,
        local: &Path,
        remote: &str,
    ) -> Result<[u8; 32], BcmrError> {
        if self.clients.is_empty() {
            return Err(BcmrError::pool_empty());
        }
        let file_size = tokio::fs::metadata(local).await?.len();
        self.request_truncate(remote, file_size).await?;
        if file_size == 0 {
            return Ok(*blake3::hash(b"").as_bytes());
        }

        let hash_task = spawn_blake3_file(local.to_path_buf());

        let local_owned = local.to_path_buf();
        let remote_owned = remote.to_owned();
        let ranges = divide_ranges(file_size, self.clients.len());
        let futs: Vec<_> = self
            .clients
            .iter_mut()
            .zip(ranges)
            .filter(|(_, (_, length))| *length > 0)
            .map(|(client, (offset, length))| {
                let local = local_owned.clone();
                let remote = remote_owned.clone();
                async move { client.put_chunked(&remote, &local, offset, length).await }
            })
            .collect();
        futures::future::try_join_all(futs).await?;

        hash_task.await.map_err(BcmrError::hash_task_join_failed)?
    }

    #[allow(dead_code)]
    pub async fn striped_get_file(
        &mut self,
        remote: &str,
        local: &Path,
        remote_size: u64,
    ) -> Result<[u8; 32], BcmrError> {
        self.striped_get_file_synced(remote, local, remote_size, false)
            .await
    }

    pub async fn striped_get_file_synced(
        &mut self,
        remote: &str,
        local: &Path,
        remote_size: u64,
        sync_before_publish: bool,
    ) -> Result<[u8; 32], BcmrError> {
        self.striped_get_file_synced_with_metadata(
            remote,
            local,
            remote_size,
            sync_before_publish,
            None,
        )
        .await
    }

    pub async fn striped_get_file_synced_with_metadata(
        &mut self,
        remote: &str,
        local: &Path,
        remote_size: u64,
        sync_before_publish: bool,
        metadata: Option<crate::core::file_metadata::PortableFileMetadata>,
    ) -> Result<[u8; 32], BcmrError> {
        self.striped_get_file_synced_with_metadata_and_overwrite(
            remote,
            local,
            remote_size,
            sync_before_publish,
            metadata,
            true,
        )
        .await
    }

    pub async fn striped_get_file_synced_with_metadata_and_overwrite(
        &mut self,
        remote: &str,
        local: &Path,
        remote_size: u64,
        sync_before_publish: bool,
        metadata: Option<crate::core::file_metadata::PortableFileMetadata>,
        overwrite: bool,
    ) -> Result<[u8; 32], BcmrError> {
        self.striped_get_file_impl(
            remote,
            local,
            remote_size,
            sync_before_publish,
            metadata,
            overwrite,
            |_| {},
            StripeHash::Return,
            &|_| {},
        )
        .await
        .map(|hash| hash.expect("requested a local hash"))
    }

    /// CLI striped download. Only publish a verified file after both the
    /// remote whole-file hash and the local staged readback have matched.
    #[allow(dead_code)]
    pub(crate) async fn download_striped(
        &mut self,
        file: &FileTransfer,
        sync: bool,
        overwrite: bool,
        verify: bool,
        on_chunk: &(impl Fn(u64) + Sync),
    ) -> Result<(), BcmrError> {
        self.striped_get_file_impl(
            &file.remote,
            &file.local,
            file.size,
            sync,
            file.metadata,
            overwrite,
            |_| {},
            if verify {
                StripeHash::Verify
            } else {
                StripeHash::Skip
            },
            on_chunk,
        )
        .await
        .map(|_| ())
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn striped_get_file_with_stage_hook<F>(
        &mut self,
        remote: &str,
        local: &Path,
        remote_size: u64,
        before_transfer: F,
    ) -> Result<[u8; 32], BcmrError>
    where
        F: FnOnce(&Path),
    {
        self.striped_get_file_impl(
            remote,
            local,
            remote_size,
            false,
            None,
            true,
            before_transfer,
            StripeHash::Return,
            &|_| {},
        )
        .await
        .map(|hash| hash.expect("requested a local hash"))
    }

    #[allow(clippy::too_many_arguments)]
    async fn striped_get_file_impl<F>(
        &mut self,
        remote: &str,
        local: &Path,
        remote_size: u64,
        sync_before_publish: bool,
        metadata: Option<crate::core::file_metadata::PortableFileMetadata>,
        overwrite: bool,
        before_transfer: F,
        hash_policy: StripeHash,
        on_chunk: &(impl Fn(u64) + Sync),
    ) -> Result<Option<[u8; 32]>, BcmrError>
    where
        F: FnOnce(&Path),
    {
        if self.clients.is_empty() {
            return Err(BcmrError::pool_empty());
        }
        let original = if matches!(hash_policy, StripeHash::Skip) {
            let info = self.first_mut().stat(remote).await?;
            if info.2 || info.0 != remote_size {
                return Err(BcmrError::InvalidInput(
                    "source changed before striped GET".into(),
                ));
            }
            Some(info)
        } else {
            None
        };
        if let Some(parent) = local
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            if !parent.exists() {
                if sync_before_publish {
                    crate::core::io::create_dir_all_durable_async(parent).await?;
                } else {
                    tokio::fs::create_dir_all(parent).await?;
                }
            }
        }
        let staging = if overwrite {
            AtomicFile::new(local)?
        } else {
            AtomicFile::new_no_replace(local)?
        };
        let f = staging.try_clone_file()?;
        f.set_len(remote_size)?;
        drop(f);

        let staging_path = staging.staging_path();
        before_transfer(&staging_path);

        let destination = std::sync::Arc::new(staging.try_clone_file()?);
        let remote_owned = remote.to_owned();
        let lanes = if matches!(hash_policy, StripeHash::Return) {
            self.clients.len()
        } else {
            self.clients.len().min(Self::stripe_limit(remote_size))
        };
        let ranges = divide_ranges(remote_size, lanes);
        let futs: Vec<_> = self
            .clients
            .iter_mut()
            .zip(ranges)
            .enumerate()
            .filter(|(index, (_, (_, length)))| *length > 0 || (remote_size == 0 && *index == 0))
            .map(|(_, (client, (offset, length)))| {
                let destination = std::sync::Arc::clone(&destination);
                let remote = remote_owned.clone();
                async move {
                    client
                        .get_chunked_to_file(&remote, destination, offset, offset, length, on_chunk)
                        .await
                }
            })
            .collect();
        futures::future::try_join_all(futs).await?;
        drop(destination);

        let hash = if let Some(original) = original {
            if self.first_mut().stat(remote).await? != original {
                return Err(BcmrError::InvalidInput(
                    "source changed during striped GET".into(),
                ));
            }
            None
        } else {
            let task = spawn_blake3_file_handle(staging.try_clone_file()?);
            let expected = if matches!(hash_policy, StripeHash::Verify) {
                Some(self.first_mut().hash(remote, 0, None).await)
            } else {
                None
            };
            let local_hash = task.await.map_err(BcmrError::hash_task_join_failed)??;
            if let Some(expected) = expected {
                if local_hash != expected? {
                    return Err(BcmrError::VerificationError(local.to_owned()));
                }
            }
            Some(local_hash)
        };
        crate::core::interrupt::check()?;
        if let Some(metadata) = metadata {
            staging.commit_with_metadata(sync_before_publish, metadata)?;
        } else {
            staging.commit(sync_before_publish)?;
        }
        Ok(hash)
    }

    #[allow(dead_code)]
    async fn request_truncate(&mut self, remote: &str, size: u64) -> Result<(), BcmrError> {
        self.clients[0]
            .request_one(
                "Truncate",
                &Message::Truncate {
                    path: remote.to_owned(),
                    size,
                },
                |m| match m {
                    Message::Ok { .. } => Ok(()),
                    other => Err(other),
                },
            )
            .await
    }

    pub(crate) async fn close_in_place(&mut self) {
        let futs = self.clients.iter_mut().map(|c| c.close_in_place());
        let _ = futures::future::join_all(futs).await;
        self.clients.clear();
    }

    pub async fn close(mut self) -> Result<(), BcmrError> {
        self.close_in_place().await;
        Ok(())
    }
}

fn divide_ranges(total: u64, n: usize) -> Vec<(u64, u64)> {
    let mut ranges = Vec::with_capacity(n);
    let chunk = total.div_ceil(n as u64);
    let mut offset = 0u64;
    for _ in 0..n {
        let length = chunk.min(total.saturating_sub(offset));
        ranges.push((offset, length));
        offset += length;
    }
    ranges
}

/// Assign jobs with Longest Processing Time first (LPT), using bytes as
/// the processing-time estimate. The returned vector is indexed by the
/// caller's original job order so callbacks and results remain stable.
fn balanced_worker_assignments(sizes: &[u64], workers: usize) -> Vec<usize> {
    if sizes.is_empty() {
        return Vec::new();
    }
    assert!(workers > 0, "non-empty work requires at least one worker");

    let worker_count = workers.min(sizes.len());
    let mut jobs: Vec<(usize, u64)> = sizes.iter().copied().enumerate().collect();
    jobs.sort_unstable_by(|(left_idx, left_size), (right_idx, right_size)| {
        right_size
            .cmp(left_size)
            .then_with(|| left_idx.cmp(right_idx))
    });

    let mut worker_loads = vec![0u64; worker_count];
    let mut assignments = vec![0usize; sizes.len()];
    for (job_idx, size) in jobs {
        let worker = worker_loads
            .iter()
            .enumerate()
            .min_by_key(|(worker_idx, load)| (**load, *worker_idx))
            .map(|(worker_idx, _)| worker_idx)
            .expect("worker_count is non-zero");
        assignments[job_idx] = worker;
        // Even an empty file has a request/response cost. Giving every job
        // at least one scheduling unit also prevents zero-byte batches from
        // collapsing onto worker 0 while the rest of the pool sits idle.
        worker_loads[worker] = worker_loads[worker].saturating_add(size.max(1));
    }
    assignments
}

fn balanced_transfer_buckets(
    files: Vec<FileTransfer>,
    workers: usize,
) -> Vec<(Vec<usize>, Vec<FileTransfer>)> {
    let sizes: Vec<u64> = files.iter().map(|file| file.size).collect();
    let assignments = balanced_worker_assignments(&sizes, workers);
    let mut buckets: Vec<(Vec<usize>, Vec<FileTransfer>)> =
        (0..workers).map(|_| (Vec::new(), Vec::new())).collect();

    for (index, file) in files.into_iter().enumerate() {
        let bucket = &mut buckets[assignments[index]];
        bucket.0.push(index);
        bucket.1.push(file);
    }
    buckets
}

#[allow(dead_code)]
fn spawn_blake3_file(
    path: std::path::PathBuf,
) -> tokio::task::JoinHandle<Result<[u8; 32], BcmrError>> {
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&path)?;
        calculate_blake3_file(file)
    })
}

fn spawn_blake3_file_handle(
    file: std::fs::File,
) -> tokio::task::JoinHandle<Result<[u8; 32], BcmrError>> {
    tokio::task::spawn_blocking(move || calculate_blake3_file(file))
}

fn calculate_blake3_file(mut file: std::fs::File) -> Result<[u8; 32], BcmrError> {
    use std::io::Seek;
    file.rewind()?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    Ok(*hasher.finalize().as_bytes())
}

#[cfg(test)]
mod scheduler_tests {
    use super::balanced_worker_assignments;

    fn loads(sizes: &[u64], assignments: &[usize], workers: usize) -> Vec<u64> {
        let mut loads = vec![0u64; workers];
        for (&size, &worker) in sizes.iter().zip(assignments) {
            loads[worker] = loads[worker].saturating_add(size);
        }
        loads
    }

    #[test]
    fn size_aware_assignment_reduces_round_robin_tail_load() {
        let sizes = [10, 1, 9, 1, 8, 1];
        let assigned = balanced_worker_assignments(&sizes, 2);
        let balanced_loads = loads(&sizes, &assigned, 2);
        let round_robin_loads = loads(&sizes, &[0, 1, 0, 1, 0, 1], 2);

        assert_eq!(balanced_loads, [13, 17]);
        assert_eq!(round_robin_loads, [27, 3]);
        assert_eq!(balanced_loads.iter().max(), Some(&17));
    }

    #[test]
    fn assignment_is_deterministic_and_handles_saturating_sizes() {
        let sizes = [u64::MAX, u64::MAX, 1, 1];
        let first = balanced_worker_assignments(&sizes, 2);
        let second = balanced_worker_assignments(&sizes, 2);

        assert_eq!(first, second);
        assert_eq!(first.len(), sizes.len());
        assert!(first.iter().all(|&worker| worker < 2));
    }

    #[test]
    fn empty_work_has_no_assignments() {
        assert!(balanced_worker_assignments(&[], 4).is_empty());
    }

    #[test]
    fn zero_length_files_still_use_all_available_workers() {
        let assigned = balanced_worker_assignments(&[0, 0, 0, 0], 4);
        let mut used = assigned;
        used.sort_unstable();
        used.dedup();
        assert_eq!(used, [0, 1, 2, 3]);
    }
}
