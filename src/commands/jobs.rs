use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Scanning,
    Running,
    Done,
    Failed,
    Interrupted,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Scanning => "scanning",
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Interrupted => "interrupted",
        }
    }
}

pub fn new_job_id() -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    format!("{ts:x}{pid:08x}")
}

pub fn validate_job_id(job_id: &str) -> Result<(), String> {
    if job_id.is_empty()
        || !job_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(
            "invalid job ID; use only ASCII letters, digits, hyphens, and underscores".to_string(),
        );
    }
    Ok(())
}

pub fn jobs_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("BCMR_JOBS_DIR") {
        let dir = PathBuf::from(custom);
        return std::path::absolute(&dir).unwrap_or(dir);
    }
    if let Some(base) = directories::BaseDirs::new() {
        return base.data_local_dir().join("bcmr").join("jobs");
    }
    #[cfg(unix)]
    let name = format!("bcmr-{}", unsafe { libc::geteuid() });
    #[cfg(not(unix))]
    let name = "bcmr";
    std::env::temp_dir().join(name).join("jobs")
}

pub fn log_path(job_id: &str) -> std::io::Result<PathBuf> {
    log_path_in(&jobs_dir(), job_id)
}

fn log_path_in(dir: &std::path::Path, job_id: &str) -> std::io::Result<PathBuf> {
    validate_job_id(job_id)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
    Ok(dir.join(format!("{}.jsonl", job_id)))
}

pub fn create_log(job_id: &str) -> io::Result<(PathBuf, File)> {
    let dir = jobs_dir();
    let path = log_path_in(&dir, job_id)?;
    crate::core::io::state_dir(&dir, true)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let log = options.open(&path)?;
    Ok((path, log))
}

pub fn open_log(path: &Path) -> io::Result<File> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("log has no parent"))?;
    crate::core::io::state_dir(dir, false)?;
    crate::core::io::open_regular(path)
}

#[derive(Serialize)]
pub struct JobInfo {
    pub schema_version: u8,
    pub r#type: &'static str,
    pub command: &'static str,
    pub job_id: String,
    pub pid: u32,
    pub log: String,
}

pub fn classify_job(latest_line: &str, pid_alive: bool) -> JobState {
    let v: serde_json::Value = match serde_json::from_str(latest_line) {
        Ok(v) => v,
        Err(_) => {
            return if pid_alive {
                JobState::Scanning
            } else {
                JobState::Interrupted
            };
        }
    };

    let event_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match event_type {
        "result" => match v.get("status").and_then(|s| s.as_str()) {
            Some("success") => JobState::Done,
            Some("error") if v["error_kind"] == "cancelled" => JobState::Interrupted,
            _ => JobState::Failed,
        },
        "target" | "plan" if pid_alive => JobState::Running,
        "progress" => {
            let scanning = v.get("scanning").and_then(|s| s.as_bool()).unwrap_or(false);
            if pid_alive {
                if scanning {
                    JobState::Scanning
                } else {
                    JobState::Running
                }
            } else {
                JobState::Interrupted
            }
        }
        _ => {
            if pid_alive {
                JobState::Scanning
            } else {
                JobState::Interrupted
            }
        }
    }
}

pub const MAX_EVENT_BYTES: usize = 1024 * 1024;

fn header_pid(header: &serde_json::Value) -> Option<u32> {
    let pid = u32::try_from(header.get("pid")?.as_u64()?).ok()?;
    (pid > 0 && pid <= i32::MAX as u32).then_some(pid)
}

pub fn validated_pid(header: &serde_json::Value, id: &str) -> io::Result<u32> {
    header_pid(header)
        .filter(|_| header.get("job_id").and_then(|j| j.as_str()) == Some(id))
        .filter(|_| header.get("type").is_none_or(|kind| kind == "submitted"))
        .ok_or_else(|| io::Error::other("invalid or mismatched job header"))
}

fn read_pid(log: &File, id: &str) -> io::Result<u32> {
    let mut line = Vec::new();
    BufReader::new(log.take(MAX_EVENT_BYTES as u64 + 1)).read_until(b'\n', &mut line)?;
    if line.len() > MAX_EVENT_BYTES {
        return Err(io::Error::other("oversized job header"));
    }
    validated_pid(
        &serde_json::from_slice(&line).map_err(io::Error::other)?,
        id,
    )
}

// Status needs just the header and last complete event, even for a multi-day transfer.
fn latest_event(log: &mut File) -> io::Result<String> {
    let len = log.metadata()?.len();
    let mut window = 8192;
    loop {
        let start = len.saturating_sub(window);
        log.seek(SeekFrom::Start(start))?;
        let mut tail = vec![0; (len - start) as usize];
        log.read_exact(&mut tail)?;
        let mut lines = tail.split(|&byte| byte == b'\n');
        if start != 0 {
            lines.next();
        }
        if !tail.ends_with(b"\n") {
            lines.next_back();
        }
        for line in lines.rev() {
            if line.len() >= MAX_EVENT_BYTES {
                return Err(io::Error::other("oversized job event"));
            }
            let line = line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            return String::from_utf8(line.to_vec()).map_err(io::Error::other);
        }
        if start == 0 || window >= (2 * MAX_EVENT_BYTES) as u64 {
            return Err(io::Error::other("missing or oversized job event"));
        }
        window *= 2;
    }
}

fn snapshot(path: &Path, id: &str) -> io::Result<(JobState, String)> {
    let mut log = open_log(path)?;
    let alive = is_pid_alive(read_pid(&log, id)?);
    let latest = latest_event(&mut log)?;
    Ok((classify_job(&latest, alive), latest))
}

pub fn job_state(job_id: &str) -> io::Result<(JobState, String)> {
    snapshot(&log_path(job_id)?, job_id).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            io::Error::new(err.kind(), format!("job '{job_id}' not found"))
        } else {
            io::Error::new(err.kind(), format!("cannot read log for '{job_id}': {err}"))
        }
    })
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    #[cfg(unix)]
    {
        unsafe {
            libc::kill(pid as i32, 0) == 0
                || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, STILL_ACTIVE,
        };
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            // Only a definitively absent PID permits garbage collection.
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0;
        let alive = GetExitCodeProcess(process, &mut code) == 0 || code == STILL_ACTIVE as u32;
        CloseHandle(process);
        alive
    }
    #[cfg(not(any(unix, windows)))]
    false
}

pub struct JobEntry {
    pub id: String,
    pub state: JobState,
    pub latest: String,
}

fn log_id(path: &Path) -> Option<&str> {
    let id = path.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    validate_job_id(id).ok()?;
    Some(id)
}

pub fn list_jobs() -> io::Result<Vec<JobEntry>> {
    let mut jobs = Vec::new();
    let dir = jobs_dir();
    let entries = match crate::core::io::state_dir(&dir, false).and_then(|_| fs::read_dir(&dir)) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(jobs),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let path = entry?.path();
        let Some(id) = log_id(&path) else { continue };
        if let Ok((state, latest)) = snapshot(&path, id) {
            jobs.push(JobEntry {
                id: id.to_owned(),
                state,
                latest,
            });
        }
    }
    jobs.sort_unstable_by(|a, b| b.id.cmp(&a.id));
    Ok(jobs)
}

pub fn remove_job(job_id: &str) -> io::Result<bool> {
    remove_job_in(&jobs_dir(), job_id)
}

pub fn remove_all_jobs() -> usize {
    remove_all_jobs_in(&jobs_dir())
}

fn remove_job_in(dir: &Path, job_id: &str) -> io::Result<bool> {
    let path = log_path_in(dir, job_id)?;
    let mut file = match open_log(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    // Never infer ownership of an unrelated file from its age or extension.
    if is_pid_alive(read_pid(&file, job_id)?)
        && !matches!(
            classify_job(&latest_event(&mut file)?, true),
            JobState::Done | JobState::Failed
        )
    {
        return Err(io::Error::other("cannot remove a running job"));
    }
    crate::core::io::remove_observed(&path, file)?;
    Ok(true)
}

fn remove_all_jobs_in(dir: &Path) -> usize {
    cleanup_jobs_in(dir, None)
}

pub const DEFAULT_GC_RETENTION_SECS: u64 = 7 * 24 * 3600;

pub fn cleanup_old_jobs(max_age_secs: u64) -> usize {
    cleanup_jobs_in(
        &jobs_dir(),
        Some(std::time::Duration::from_secs(max_age_secs)),
    )
}

fn cleanup_jobs_in(dir: &Path, age: Option<std::time::Duration>) -> usize {
    if crate::core::io::state_dir(dir, false).is_err() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = log_id(&path) else { continue };
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file()
            || age.is_some_and(|retention| {
                meta.modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_none_or(|elapsed| elapsed <= retention)
            })
        {
            continue;
        }
        if matches!(remove_job_in(dir, id), Ok(true)) {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    fn jobs_dir_env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn cancellation_remains_visible_after_worker_exit() {
        for alive in [true, false] {
            assert_eq!(
                classify_job(
                    r#"{"type":"result","status":"error","error_kind":"cancelled"}"#,
                    alive
                ),
                JobState::Interrupted
            );
            assert_eq!(
                classify_job(
                    r#"{"type":"result","status":"error","error_kind":"io"}"#,
                    alive
                ),
                JobState::Failed
            );
        }
    }

    #[test]
    fn gc_only_removes_old_inactive_matching_jobs() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        for (name, data) in [
            ("personal.txt", "unrelated".to_owned()),
            ("other.jsonl", "{}".to_owned()),
            (
                "active.jsonl",
                serde_json::json!({"job_id":"active","pid":std::process::id()}).to_string(),
            ),
            (
                "spoof.jsonl",
                r#"{"job_id":"another","pid":999999}"#.to_owned(),
            ),
            ("old.jsonl", r#"{"job_id":"old","pid":999999}"#.to_owned()),
            ("new.jsonl", r#"{"job_id":"new","pid":999999}"#.to_owned()),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, data).unwrap();
            if name != "new.jsonl" {
                filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(42, 0)).unwrap();
            }
        }
        assert_eq!(
            cleanup_jobs_in(dir.path(), Some(Duration::from_secs(60))),
            1
        );
        assert!(!dir.path().join("old.jsonl").exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 5);
        assert!(remove_job_in(dir.path(), "active").is_err());
        assert!(remove_job_in(dir.path(), "other").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn job_reads_and_cleanup_do_not_follow_links() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("other");
        let link = dir.path().join("link.jsonl");
        fs::write(&target, r#"{"job_id":"link","pid":999999}"#).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_log(&link).is_err());
        assert_eq!(remove_all_jobs_in(dir.path()), 0);
        assert!(target.exists() && link.is_symlink());
    }

    #[test]
    fn snapshot_reads_long_tail_and_ignores_split_event() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({"job_id":"long","pid":std::process::id()})
        )
        .unwrap();
        let last = serde_json::json!({"type":"progress","file":"界".repeat(20000)}).to_string();
        writeln!(f, "{last}").unwrap();
        f.write_all(b"{\"type\":\"pro").unwrap();
        assert_eq!(snapshot(&path, "long").unwrap(), (JobState::Running, last));
    }

    #[test]
    fn snapshot_requires_a_complete_bounded_result_after_a_real_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.jsonl");
        let header =
            serde_json::json!({"job_id":"live","pid":std::process::id(),"type":"submitted"});
        let result = r#"{"type":"result","status":"success"}"#;
        fs::write(&path, format!("{header}\n{result}")).unwrap();
        assert_eq!(snapshot(&path, "live").unwrap().0, JobState::Scanning);
        assert!(remove_job_in(dir.path(), "live").is_err());
        fs::write(&path, format!("{header}\n{result}\n")).unwrap();
        assert_eq!(snapshot(&path, "live").unwrap().0, JobState::Done);
        let padding = " ".repeat(MAX_EVENT_BYTES - result.len());
        fs::write(&path, format!("{header}\n{result}{padding}\n")).unwrap();
        assert!(snapshot(&path, "live").is_err());
        let invalid = serde_json::json!({
            "job_id":"live","pid":std::process::id(),"type":"result","status":"success"
        });
        fs::write(&path, format!("{invalid}\n")).unwrap();
        assert!(snapshot(&path, "live").is_err());
    }

    #[test]
    fn test_remove_job_in_deletes_existing_log() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("abc.jsonl"),
            r#"{"pid":999999,"job_id":"abc"}"#,
        )
        .unwrap();
        assert!(remove_job_in(dir.path(), "abc").unwrap());
        assert!(!dir.path().join("abc.jsonl").exists());
    }

    #[test]
    fn test_remove_job_in_returns_false_for_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!remove_job_in(dir.path(), "nope").unwrap());
    }

    #[test]
    fn job_apis_reject_unsafe_ids_without_touching_logs_outside_jobs_dir() {
        let _guard = jobs_dir_env_lock();
        let root = tempfile::tempdir().unwrap();
        let jobs = root.path().join("jobs");
        std::fs::create_dir(&jobs).unwrap();
        let outside = root.path().join("outside.jsonl");
        std::fs::write(
            &outside,
            "{\"pid\":999999}\n{\"type\":\"result\",\"status\":\"success\"}\n",
        )
        .unwrap();

        let previous = std::env::var_os("BCMR_JOBS_DIR");
        std::env::set_var("BCMR_JOBS_DIR", &jobs);
        let results: Vec<_> = [
            "",
            "/absolute",
            "has/slash",
            "has\\backslash",
            ".",
            "..",
            "../outside",
            "\0",
        ]
        .into_iter()
        .map(|id| (id, job_state(id), remove_job(id)))
        .collect();
        match previous {
            Some(value) => std::env::set_var("BCMR_JOBS_DIR", value),
            None => std::env::remove_var("BCMR_JOBS_DIR"),
        }

        for (id, state, removed) in results {
            assert!(state.is_err(), "unsafe ID must not read a log: {id:?}");
            assert!(removed.is_err(), "unsafe ID must not remove a log: {id:?}");
        }
        assert!(outside.exists(), "outside log must remain untouched");
    }

    #[test]
    fn test_remove_all_jobs_in_drops_only_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["a", "b"] {
            std::fs::write(
                dir.path().join(format!("{id}.jsonl")),
                serde_json::json!({"job_id": id, "pid": 999999}).to_string(),
            )
            .unwrap();
        }
        std::fs::write(dir.path().join("readme.txt"), "keep").unwrap();
        let removed = remove_all_jobs_in(dir.path());
        assert_eq!(removed, 2);
        assert!(dir.path().join("readme.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_all_jobs_in_skips_active_pid() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("active.jsonl");
        let stale = dir.path().join("stale.jsonl");
        std::fs::write(
            &active,
            format!("{{\"pid\":{},\"job_id\":\"active\"}}\n", std::process::id()),
        )
        .unwrap();
        std::fs::write(&stale, "{\"pid\":999999,\"job_id\":\"stale\"}\n").unwrap();
        let removed = remove_all_jobs_in(dir.path());
        assert_eq!(removed, 1);
        assert!(active.exists(), "active log must survive");
        assert!(!stale.exists(), "stale log must be removed");
    }
}
