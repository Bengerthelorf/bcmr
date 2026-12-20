use std::process::Command;
use std::time::{Duration, Instant};

fn bcmr() -> Command {
    Command::new(env!("CARGO_BIN_EXE_bcmr"))
}

#[test]
fn json_copy_runs_in_the_foreground_and_emits_a_terminal_result() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    std::fs::write(&source, b"foreground-json").unwrap();

    let output = bcmr()
        .args(["--json", "copy"])
        .arg(&source)
        .arg(&destination)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(&destination).unwrap(), b"foreground-json");

    let stdout = String::from_utf8(output.stdout).unwrap();
    let last: serde_json::Value =
        serde_json::from_str(stdout.lines().last().expect("terminal JSON line")).unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["status"], "success");
    assert!(last.get("job_id").is_none(), "--json must not submit a job");
}

#[test]
fn json_remove_without_explicit_consent_is_structured_and_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let victim = temp.path().join("keep.txt");
    std::fs::write(&victim, b"keep").unwrap();

    let output = bcmr()
        .args(["--json", "remove"])
        .arg(&victim)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(victim.exists(), "JSON output must never authorize deletion");

    let stdout = String::from_utf8(output.stdout).unwrap();
    let last: serde_json::Value =
        serde_json::from_str(stdout.lines().last().expect("structured error line")).unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["status"], "error");
    assert_eq!(last["error_kind"], "confirmation_required");
}

#[test]
fn explicit_background_job_emits_submitted_and_terminal_events() {
    let temp = tempfile::tempdir().unwrap();
    let jobs = temp.path().join("jobs");
    let victim = temp.path().join("remove.txt");
    std::fs::write(&victim, b"remove").unwrap();

    let output = bcmr()
        .env("BCMR_JOBS_DIR", &jobs)
        .args(["--json", "--background", "remove", "--force", "--yes"])
        .arg(&victim)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let submitted: serde_json::Value = serde_json::from_slice(output.stdout.trim_ascii()).unwrap();
    assert_eq!(submitted["type"], "submitted");
    let log = std::path::PathBuf::from(submitted["log"].as_str().unwrap());

    let deadline = Instant::now() + Duration::from_secs(5);
    let contents = loop {
        let contents = std::fs::read_to_string(&log).unwrap_or_default();
        if contents.lines().any(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .is_ok_and(|event| event["type"] == "result")
        }) {
            break contents;
        }
        assert!(
            Instant::now() < deadline,
            "background job did not emit a terminal event:\n{contents}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };

    assert!(!victim.exists());
    let first: serde_json::Value = serde_json::from_str(contents.lines().next().unwrap()).unwrap();
    assert_eq!(first["type"], "submitted");
    let last: serde_json::Value = serde_json::from_str(contents.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["status"], "success");
}

fn json_events(output: &std::process::Output) -> Vec<serde_json::Value> {
    let text = std::str::from_utf8(&output.stdout).unwrap();
    let events: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "result")
            .count(),
        1,
        "{output:?}"
    );
    assert_eq!(events.last().unwrap()["type"], "result", "{text}");
    assert!(events.iter().all(|e| e["schema_version"] == 1), "{text}");
    events
}

#[test]
fn json_reports_invalid_arguments_and_configuration_before_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    for (args, code) in [
        (vec!["copy", "--json", "--bandwidth-limit=0", "a", "b"], 2),
        (vec!["copy", "--json", "-P129", "a", "b"], 2),
        (vec!["copy", "--json", "-j129", "a", "b"], 2),
        (vec!["copy", "--json", "a"], 2),
        (vec!["move", "--json", "a"], 2),
        (
            vec!["--json", "--config", "absent.toml", "copy", "a", "b"],
            64,
        ),
        (
            vec!["--json", "copy", "--test-mode=speed_limit:0", "a", "b"],
            2,
        ),
        (
            vec!["--json", "--profile", "absent-profile", "move", "a", "b"],
            64,
        ),
    ] {
        let out = bcmr().current_dir(temp.path()).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        let events = json_events(&out);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["error_kind"], "invalid_input");
    }
}

#[cfg(unix)]
#[test]
fn invalid_utf8_operand_does_not_panic_or_operate_on_a_lossy_name() {
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::tempdir().unwrap();
    let literal = temp.path().join("bad\u{fffd}");
    std::fs::write(&literal, b"preserve").unwrap();
    let out = bcmr()
        .current_dir(temp.path())
        .args(["remove", "--json", "-f"])
        .arg(std::ffi::OsStr::from_bytes(b"bad\xff"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(json_events(&out)[0]["error_kind"], "invalid_input");
    assert_eq!(std::fs::read(literal).unwrap(), b"preserve");
}

#[test]
fn json_fanout_reports_each_target_and_one_aggregate_outcome() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("src"), b"input").unwrap();
    std::fs::write(temp.path().join("occupied"), b"keep").unwrap();
    let out = bcmr()
        .current_dir(temp.path())
        .args(["--json", "move", "src", "--to", "first", "--to", "occupied"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let events = json_events(&out);
    let targets: Vec<_> = events.iter().filter(|e| e["type"] == "target").collect();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["status"], "success");
    assert_eq!(targets[1]["status"], "error");
    let summary = events.last().unwrap();
    assert_eq!(summary["command"], "move");
    assert_eq!(summary["status"], "error");
    assert_eq!(summary["targets_total"], 2);
    assert_eq!(summary["targets_failed"], 1);
    assert_eq!(summary["targets_attempted"], 2);
    assert_eq!(targets[0]["backend"], "local");
    assert_eq!(targets[0]["index"], 0);
    for progress in events.iter().filter(|e| e["type"] == "progress") {
        assert!(progress["target_index"].is_u64());
    }
    assert_eq!(summary["bytes_total"], 5);
    assert_eq!(std::fs::read(temp.path().join("src")).unwrap(), b"input");
    assert_eq!(
        std::fs::read(temp.path().join("occupied")).unwrap(),
        b"keep"
    );
}

#[test]
fn json_remove_dry_run_lists_entries_without_claiming_progress() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("dir")).unwrap();
    std::fs::write(temp.path().join("dir/file"), b"data").unwrap();
    let out = bcmr()
        .current_dir(temp.path())
        .args(["--json", "remove", "--dry-run", "-r", "dir"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let events = json_events(&out);
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["action"], "remove");
    assert_eq!(events[1]["kind"], "directory");
    assert_eq!(events[2]["items_planned"], 2);
    assert_eq!(events[2]["bytes_transferred"], 0);
    assert!(temp.path().join("dir/file").is_file());
}

#[test]
fn verified_append_and_move_never_publish_or_discard_unmatched_content() {
    for flags in [&["copy", "-V"][..], &["move", "-V"], &["move"]] {
        for previous in [&b"wrong!"[..], b"wr"] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::write(temp.path().join("src"), b"source").unwrap();
            std::fs::write(temp.path().join("dst"), previous).unwrap();
            let out = bcmr()
                .current_dir(temp.path())
                .arg("--json")
                .args(flags)
                .args(["--append", "src", "--to", "dst"])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(2), "{out:?}");
            let events = json_events(&out);
            let last = events.last().unwrap();
            assert_eq!(last["error_kind"], "verification_failed", "{out:?}");
            assert_ne!(last["verified"], true);
            assert_eq!(std::fs::read(temp.path().join("src")).unwrap(), b"source");
            assert_eq!(std::fs::read(temp.path().join("dst")).unwrap(), previous);
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
        }
    }
}

#[test]
fn local_move_honors_an_explicit_append_prefix_even_with_force() {
    for flags in ["-Vfy", "-fy", "-V", "-nVfy"] {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("from"), b"source").unwrap();
        std::fs::write(temp.path().join("to"), b"other!").unwrap();
        let run = || {
            bcmr()
                .current_dir(temp.path())
                .args(["move", "--json", flags, "--append", "from", "to"])
                .output()
                .unwrap()
        };
        let out = run();
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(
            json_events(&out).last().unwrap()["error_kind"],
            "verification_failed"
        );
        assert_eq!(std::fs::read(temp.path().join("from")).unwrap(), b"source");
        assert_eq!(std::fs::read(temp.path().join("to")).unwrap(), b"other!");
        std::fs::write(temp.path().join("to"), b"sou").unwrap();
        let out = run();
        assert!(out.status.success(), "{out:?}");
        let events = json_events(&out);
        let result = events.last().unwrap();
        if flags.contains('n') {
            assert_eq!(events[0]["action"], "append");
            assert!(temp.path().join("from").exists());
        } else {
            assert_eq!(result["verified"] == true, flags.contains('V'));
            assert_eq!(result["bytes_skipped"], 3);
            assert_eq!(std::fs::read(temp.path().join("to")).unwrap(), b"source");
            assert!(!temp.path().join("from").exists());
        }
    }
}

#[test]
fn move_reports_verification_only_for_copied_payloads() {
    for also_rename in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("target/tree")).unwrap();
        std::fs::create_dir(temp.path().join("tree")).unwrap();
        std::fs::write(temp.path().join("tree/value"), b"payload").unwrap();
        let mut cmd = bcmr();
        cmd.current_dir(temp.path())
            .args(["--json", "move", "-rV", "tree"]);
        if also_rename {
            std::fs::write(temp.path().join("empty"), b"").unwrap();
            cmd.arg("empty");
        }
        let out = cmd.arg("target").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let events = json_events(&out);
        let result = events.last().unwrap();
        assert_eq!(result["verified"] == true, !also_rename);
        assert_eq!(
            std::fs::read(temp.path().join("target/tree/value")).unwrap(),
            b"payload"
        );
        assert!(!temp.path().join("tree").exists());
    }
}

#[test]
fn json_skips_and_empty_files_are_counted_without_inflating_speed() {
    let temp = tempfile::tempdir().unwrap();
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(dst.join("src")).unwrap();
    for (name, input, prefix) in [
        ("a", "abcdef", "abc"),
        ("b", "12345", "12345"),
        ("empty", "", ""),
    ] {
        std::fs::write(src.join(name), input).unwrap();
        std::fs::write(dst.join("src").join(name), prefix).unwrap();
    }
    let out = bcmr()
        .current_dir(temp.path())
        .args(["--json", "copy", "-rV", "-j", "2", "--append", "src", "dst"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let events = json_events(&out);
    let last = events.last().unwrap();
    assert_eq!(last["bytes_total"], 11);
    assert_eq!(last["bytes_transferred"], 3);
    assert_eq!(last["bytes_skipped"], 8);
    let last_progress = events
        .iter()
        .rev()
        .find(|e| e["type"] == "progress")
        .unwrap();
    assert_eq!(last_progress["phase"], "finalizing");
    assert!(last_progress.get("eta_secs").is_none());
    assert_eq!(last["items_done"], 3);
    assert_eq!(last["items_total"], 3);
    assert_eq!(last["verified"], true);
    assert_eq!(std::fs::read(dst.join("src/a")).unwrap(), b"abcdef");
}

#[test]
fn json_native_rename_and_removal_do_not_report_payload_throughput() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("from"), b"data").unwrap();
    for args in [
        vec!["--json", "move", "from", "to"],
        vec!["--json", "remove", "-fy", "to"],
    ] {
        let out = bcmr()
            .current_dir(temp.path())
            .args(&args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        let events = json_events(&out);
        let result = events.last().unwrap();
        assert_eq!(result["backend"], "local");
        assert_eq!(result["bytes_done"], 4);
        assert_eq!(result["bytes_transferred"], 0);
        assert_eq!(result["avg_speed_bps"], 0);
        assert_ne!(result["verified"], true);
        if args[1] == "move" {
            assert_eq!(result["bytes_renamed"], 4);
            assert_eq!(std::fs::read(temp.path().join("to")).unwrap(), b"data");
        }
    }
    assert!(!temp.path().join("from").exists());
    assert!(!temp.path().join("to").exists());
}

#[test]
fn json_fanout_preview_identifies_targets_without_writing() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("src"), b"input").unwrap();
    let out = bcmr()
        .current_dir(temp.path())
        .args([
            "copy",
            "--json",
            "--dry-run",
            "src",
            "--to",
            "first",
            "--to",
            "second",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let events = json_events(&out);
    let plan_targets: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "plan")
        .map(|event| event["target_index"].as_u64().unwrap())
        .collect();
    assert_eq!(plan_targets, [0, 1]);
    assert_eq!(events.last().unwrap()["items_planned"], 2);
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
}
