use crate::core::move_file::LocalCleanupPlan;
use crate::core::remote::{
    self, backend, parse_remote_path, RemoteCleanupPlan, RemotePath, RemoteTreeEntry,
    SftpCleanupPlan,
};
use anyhow::Result;
use std::path::PathBuf;

/// Freeze the eligible namespace before any fan-out target starts copying.
/// Both implementations remove selected entries without following links or
/// recursively rediscovering source contents after the copy has finished.
pub(crate) struct MoveCleanupPlan {
    local: LocalCleanupPlan,
    remote: RemoteCleanupPlan,
    sftp: SftpCleanupPlan,
}

impl MoveCleanupPlan {
    pub(crate) async fn capture(sources: &[PathBuf], excludes: &[regex::Regex]) -> Result<Self> {
        let _waiting = crate::ui::runner::ProgressRunner::waiting("Selecting sources");
        crate::core::interrupt::check()?;
        let mut local_sources = Vec::new();
        let mut remote_sources = Vec::new();
        for source in sources {
            if let Some(remote) = parse_remote_path(&source.to_string_lossy()) {
                remote_sources.push(remote);
            } else {
                local_sources.push(source.clone());
            }
        }
        // Capture local paths before the first SSH command; a remote connection
        // may overlap with another process creating files in a local source.
        let local = LocalCleanupPlan::capture_for_transfer(&local_sources, excludes)?;
        let mut ssh_sources = Vec::new();
        let mut sftp_sources = Vec::new();
        for remote in remote_sources {
            if backend::is_sftp(&remote.ssh_target()).await? {
                sftp_sources.push(remote);
            } else {
                ssh_sources.push(remote);
            }
        }
        let remote = RemoteCleanupPlan::capture(&ssh_sources, excludes).await?;
        let sftp = SftpCleanupPlan::capture(&sftp_sources, excludes).await?;
        Ok(Self {
            local,
            remote,
            sftp,
        })
    }

    pub(crate) fn local_mut(&mut self) -> &mut LocalCleanupPlan {
        &mut self.local
    }

    pub(crate) fn local_inventory(&self) -> Result<crate::core::traversal::LocalInventory> {
        Ok(self.local.transfer_inventory()?)
    }

    pub(crate) async fn remote_inventory(
        cleanup: Option<&Self>,
        source: &RemotePath,
        preserve_links: bool,
        excludes: &[regex::Regex],
    ) -> Result<Vec<RemoteTreeEntry>> {
        use crate::core::error::BcmrError;
        use crate::core::interrupt::read_only;
        let Some(plan) = cleanup else {
            return Ok(
                read_only(remote::inventory_remote(source, preserve_links, excludes)).await?,
            );
        };
        if crate::core::traversal::is_remote_entry_excluded(&source.path, "", excludes) {
            return Ok(Vec::new());
        }
        let changed = || BcmrError::SourceChanged(source.display().into());
        let captured = plan
            .remote
            .trees
            .get(source)
            .or_else(|| plan.sftp.trees.get(source))
            .ok_or_else(changed)?;
        let selected = captured
            .iter()
            .map(|entry| (entry.path.as_str(), entry))
            .collect::<std::collections::HashMap<_, _>>();
        let current = read_only(remote::inventory_remote_selected(source, true, |path| {
            !selected.contains_key(path)
        }))
        .await?;
        if current.len() != captured.len()
            || current.iter().any(|entry| {
                selected.get(entry.path.as_str()).is_none_or(|original| {
                    original.is_dir != entry.is_dir
                        || original.link_target != entry.link_target
                        || (!entry.is_dir && original.size != entry.size)
                })
            })
        {
            return Err(changed().into());
        }
        Ok(current)
    }

    pub(crate) async fn remove(&self) -> Result<()> {
        let _waiting = crate::ui::runner::ProgressRunner::waiting("Finalizing move");
        // Validate both remote manifests before either transport removes a leaf.
        crate::core::interrupt::read_only(self.remote.validate()).await?;
        crate::core::interrupt::read_only(self.sftp.validate()).await?;
        crate::core::interrupt::check()?;
        self.sftp.remove().await?;
        crate::core::interrupt::check()?;
        self.remote.remove().await?;
        crate::core::interrupt::check()?;
        self.local.remove().await?;
        crate::core::interrupt::check()?;
        Ok(())
    }
}
