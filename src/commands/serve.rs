use crate::core::protocol::{
    CAP_AEAD, CAP_DEDUP, CAP_DIRECT_TCP, CAP_FAST, CAP_LZ4, CAP_PUT_OFFSET, CAP_SYNC, CAP_ZSTD,
};
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use tokio::io;

mod filesystem;
mod handlers;
mod listing;
mod rendezvous;
mod session;

pub(super) const SERVER_CAPS: u8 = CAP_LZ4
    | CAP_ZSTD
    | CAP_DEDUP
    | CAP_FAST
    | CAP_SYNC
    | CAP_DIRECT_TCP
    | CAP_AEAD
    | CAP_PUT_OFFSET;

fn resolve_root(arg: Option<PathBuf>) -> Result<PathBuf> {
    let raw = match arg {
        Some(p) => p,
        None => directories::UserDirs::new()
            .map(|u| u.home_dir().to_path_buf())
            .ok_or_else(|| anyhow::anyhow!("no $HOME to use as default --root"))?,
    };
    std::fs::create_dir_all(&raw)?;
    Ok(std::fs::canonicalize(&raw)?)
}

pub(super) fn validate_path(raw: &str, root: &Path) -> Result<PathBuf> {
    if raw.contains('\0') {
        bail!("path contains null byte");
    }
    let raw_path = Path::new(raw);

    for component in raw_path.components() {
        if matches!(component, std::path::Component::ParentDir) {
            bail!("path contains '..'");
        }
    }

    // Anchor relative paths to `root`, not the process cwd: SSH launches
    // `bcmr serve` at $HOME, which differs from `--root`.
    let resolved = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        root.join(raw_path)
    };

    let canonical = canonicalize_with_ancestor(&resolved)?;
    if !canonical.starts_with(root) {
        bail!(
            "path {} escapes server root {}",
            canonical.display(),
            root.display()
        );
    }
    Ok(canonical)
}

fn canonicalize_with_ancestor(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        return Ok(std::fs::canonicalize(path)?);
    }
    let mut ancestor = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !ancestor.exists() {
        match ancestor.file_name() {
            Some(n) => tail.push(n.to_os_string()),
            None => break,
        }
        if !ancestor.pop() {
            break;
        }
    }
    let mut out = if ancestor.as_os_str().is_empty() {
        std::env::current_dir()?
    } else if ancestor.exists() {
        std::fs::canonicalize(&ancestor)?
    } else {
        return Err(anyhow::anyhow!(
            "no existing ancestor for {}",
            path.display()
        ));
    };
    for seg in tail.iter().rev() {
        out.push(seg);
    }
    Ok(out)
}

pub async fn run(root: Option<PathBuf>) -> Result<()> {
    let root = resolve_root(root)?;
    let mut stdin = io::stdin();
    let mut stdout = io::stdout();
    tokio::select! {
        biased;
        _ = crate::core::interrupt::cancelled() => Err(crate::core::interrupt::error().into()),
        result = session::run_session(&mut stdin, &mut stdout, &root, true, true, None) => result,
    }
}

// The standalone listener has no peer authentication. SSH stdio and
// authenticated direct channels use separate entry points.
const MAX_LOCAL_SESSIONS: usize = 16;

fn listener_root(root: Option<PathBuf>) -> Result<filesystem::RootFs> {
    let requested = root.ok_or_else(|| {
        anyhow::anyhow!(
        "bcmr serve --listen requires an explicit --root pointing to a dedicated local directory"
    )
    })?;
    let root = std::fs::canonicalize(requested)?;
    let includes_home = directories::UserDirs::new()
        .and_then(|dirs| std::fs::canonicalize(dirs.home_dir()).ok())
        .is_some_and(|home| home.starts_with(&root));
    if root.parent().is_none() || includes_home || !root.is_dir() {
        bail!("bcmr serve --listen requires a dedicated --root directory that excludes the home directory and filesystem root");
    }
    filesystem::RootFs::new(&root)
}

pub async fn run_listen(root: Option<PathBuf>, addr: std::net::SocketAddr) -> Result<()> {
    if !addr.ip().is_loopback() {
        bail!("bcmr serve --listen only accepts loopback addresses because this transport has no peer authentication. Use SSH for remote access");
    }
    let filesystem = listener_root(root)?;
    eprintln!(
        "bcmr serve --listen: local clients can read and write under --root without authentication"
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    use tokio::io::AsyncWriteExt as _;
    let mut stdout = io::stdout();
    stdout
        .write_all(format!("LISTENING {bound}\n").as_bytes())
        .await?;
    stdout.flush().await?;

    let mut sessions = tokio::task::JoinSet::new();
    let shutdown = crate::core::interrupt::cancelled();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            completed = sessions.join_next(), if !sessions.is_empty() => {
                if let Some(Err(error)) = completed {
                    eprintln!("bcmr serve: session task stopped: {error}");
                }
            }
            accept = listener.accept(), if sessions.len() < MAX_LOCAL_SESSIONS => {
                let (stream, peer) = accept?;
                let filesystem = filesystem.clone();
                sessions.spawn(async move {
                    let (mut reader, mut writer) = stream.into_split();
                    if let Err(e) =
                        session::run_session_bound(&mut reader, &mut writer, filesystem, false, false, None).await
                    {
                        eprintln!("bcmr serve: session from {peer} failed: {}", crate::ui::utils::terminal_text(&e.to_string()));
                    }
                });
            }
            _ = &mut shutdown => {
                if crate::core::interrupt::exit_code() == 143 {
                    sessions.shutdown().await;
                    return Err(crate::core::interrupt::error().into());
                }
                let n = sessions.len();
                eprintln!("bcmr serve: shutdown requested, draining {n} session(s) (10s budget)");
                let drained = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    async { while sessions.join_next().await.is_some() {} },
                )
                .await;
                if drained.is_err() {
                    eprintln!("bcmr serve: drain timed out, aborting {} live session(s)", sessions.len());
                    sessions.abort_all();
                    while sessions.join_next().await.is_some() {}
                }
                return Ok(());
            }
        }
    }
}
