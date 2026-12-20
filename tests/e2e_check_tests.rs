use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime};

fn bcmr_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bcmr"))
}

fn run_bcmr(args: &[&str]) -> (bool, String, String) {
    let output = Command::new(bcmr_bin())
        .args(args)
        .output()
        .expect("failed to execute bcmr");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn local_tree_roundtrips_distinct_non_utf8_paths_in_plans_and_comparisons() {
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(bcmr_bin())
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.stderr.is_empty(), "{out:?}");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    fs::create_dir(dir.path().join("source")).unwrap();
    let first = std::ffi::OsStr::from_bytes(b"x\xfe");
    let second = std::ffi::OsStr::from_bytes(b"x\xff");
    fs::write(dir.path().join("source").join(first), b"first").unwrap();
    fs::write(dir.path().join("source").join(second), b"other").unwrap();
    fs::write(dir.path().join("source/x\u{fffd}"), b"third").unwrap();
    let dry = run(&["copy", "-rn", "--json", "source", "dest"]);
    assert!(dry
        .iter()
        .any(|e| e["path_bytes_hex"] == "736f757263652f78ff"
            && e["destination_bytes_hex"] == "646573742f78ff"));
    assert!(!dir.path().join("dest").exists());
    // A local wildcard can discover non-UTF-8 top-level arguments, even
    // when the original command line is valid UTF-8.
    let moves = run(&["move", "-n", "--json", "source/x*", "out/"]);
    assert!(
        moves.iter().any(|e| {
            e["path_bytes_hex"] == "2e2f736f757263652f78ff"
                && e["destination_bytes_hex"] == "6f75742f78ff"
                && e["action"] == "move"
        }),
        "{moves:?}"
    );
    let fanout = run(&[
        "move",
        "-n",
        "--json",
        "source/x*",
        "--to",
        "out/",
        "--to",
        "other/",
    ]);
    assert!(
        fanout.iter().any(|e| {
            e["path_bytes_hex"] == "2e2f736f757263652f78fe" && e["action"] == "remove_source"
        }),
        "{fanout:?}"
    );
    assert!(!dir.path().join("out").exists());
    assert!(!dir.path().join("other").exists());
    let copied = run(&["copy", "-rV", "--json", "source", "dest"]);
    assert_eq!(copied.last().unwrap()["status"], "success");
    let args = ["check", "-rV", "--json", "source/.", "dest"];
    let report = run(&args);
    assert_eq!(report[0]["in_sync"], true);
    assert_eq!(report[0]["summary"]["hashed_files"], 3);
    fs::write(dir.path().join("dest").join(first), b"wrong").unwrap();
    fs::remove_file(dir.path().join("dest").join(second)).unwrap();
    let report = run(&args);
    assert_eq!(report[0]["in_sync"], false);
    assert_eq!(report[0]["modified"][0]["path_bytes_hex"], "78fe");
    assert_eq!(report[0]["added"][0]["path_bytes_hex"], "78ff");
    assert_eq!(report[0]["summary"]["hashed_files"], 2);
    let removal = run(&["remove", "-rn", "--json", "source"]);
    assert!(removal
        .iter()
        .any(|e| e["path_bytes_hex"] == "736f757263652f78ff"));
    assert!(dir.path().join("source").join(second).exists());

    fs::create_dir(dir.path().join("other")).unwrap();
    fs::write(dir.path().join("other").join(second), b"unique").unwrap();
    let collision = run(&["move", "-fy", "--json", "source/x*", "other/x*", "out/"]);
    let result = collision.last().unwrap();
    assert_eq!(result["status"], "error");
    assert_eq!(result["error_kind"], "invalid_input");
    assert_eq!(
        fs::read(dir.path().join("source").join(second)).unwrap(),
        b"other"
    );
    assert_eq!(
        fs::read(dir.path().join("other").join(second)).unwrap(),
        b"unique"
    );
    assert!(!dir.path().join("out").exists());
}

#[test]
fn e2e_check_redirected_human_output_has_no_ansi_sequences() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.bin");
    let destination = dir.path().join("destination.bin");
    fs::write(&source, b"same").unwrap();
    fs::write(&destination, b"same").unwrap();

    let (ok, stdout, stderr) = run_bcmr(&[
        "check",
        source.to_str().unwrap(),
        destination.to_str().unwrap(),
    ]);
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("In sync."), "{stdout:?}");
    assert!(
        !stdout.contains('\u{1b}'),
        "redirected output leaked ANSI: {stdout:?}"
    );
}

#[test]
fn e2e_check_multi_source_into_dir_does_not_false_missing() {
    let dir = tempfile::tempdir().unwrap();
    let src_a = dir.path().join("a.txt");
    let src_b = dir.path().join("b.txt");
    let dst = dir.path().join("dst");
    fs::create_dir(&dst).unwrap();
    fs::write(&src_a, b"alpha").unwrap();
    fs::write(&src_b, b"beta").unwrap();
    fs::write(dst.join("a.txt"), b"alpha").unwrap();
    fs::write(dst.join("b.txt"), b"beta").unwrap();
    fs::write(dst.join("c.txt"), b"unrelated").unwrap();

    let (ok, stdout, _stderr) = run_bcmr(&[
        "check",
        src_a.to_str().unwrap(),
        src_b.to_str().unwrap(),
        dst.to_str().unwrap(),
        "--json",
    ]);
    assert!(ok);
    assert!(stdout.contains("\"in_sync\":true"), "got: {stdout}");
    assert!(!stdout.contains("c.txt"), "sibling leaked: {stdout}");
}

#[test]
fn e2e_check_multi_source_detects_real_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let src_a = dir.path().join("a.txt");
    let src_b = dir.path().join("b.txt");
    let dst = dir.path().join("dst");
    fs::create_dir(&dst).unwrap();
    fs::write(&src_a, b"alpha").unwrap();
    fs::write(&src_b, b"beta").unwrap();
    fs::write(dst.join("a.txt"), b"alpha-MODIFIED").unwrap();

    let (_, stdout, _stderr) = run_bcmr(&[
        "check",
        src_a.to_str().unwrap(),
        src_b.to_str().unwrap(),
        dst.to_str().unwrap(),
        "--json",
    ]);
    assert!(stdout.contains("\"in_sync\":false"));
    assert!(stdout.contains("\"modified\":[{\"path\":\"a.txt\""));
    assert!(stdout.contains("\"added\":[{\"path\":\"b.txt\""));
    assert!(!stdout.contains("c.txt"));
}

#[test]
fn e2e_check_same_content_drifted_mtime_into_dir_is_in_sync() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("x.bin");
    let dst_dir = dir.path().join("dst");
    fs::create_dir(&dst_dir).unwrap();
    let dst = dst_dir.join("x.bin");
    fs::write(&src, b"1234567890").unwrap();
    fs::write(&dst, b"1234567890").unwrap();

    let old = SystemTime::now() - Duration::from_secs(3600);
    let ft = filetime::FileTime::from_system_time(old);
    filetime::set_file_mtime(&dst, ft).unwrap();

    let (ok, stdout, _stderr) = run_bcmr(&[
        "check",
        src.to_str().unwrap(),
        dst_dir.to_str().unwrap(),
        "--json",
    ]);
    assert!(ok, "expected exit 0, got: {stdout}");
    assert!(stdout.contains("\"in_sync\":true"), "got: {stdout}");
}

#[test]
fn e2e_check_same_content_drifted_mtime_with_no_hash_reports_modified() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("x.bin");
    let dst_dir = dir.path().join("dst");
    fs::create_dir(&dst_dir).unwrap();
    let dst = dst_dir.join("x.bin");
    fs::write(&src, b"1234567890").unwrap();
    fs::write(&dst, b"1234567890").unwrap();

    let old = SystemTime::now() - Duration::from_secs(3600);
    let ft = filetime::FileTime::from_system_time(old);
    filetime::set_file_mtime(&dst, ft).unwrap();

    let (_, stdout, _stderr) = run_bcmr(&[
        "check",
        "--no-hash",
        src.to_str().unwrap(),
        dst_dir.to_str().unwrap(),
        "--json",
    ]);
    assert!(stdout.contains("\"in_sync\":false"), "got: {stdout}");
    assert!(
        stdout.contains("\"modified\":[{\"path\":\"x.bin\""),
        "got: {stdout}"
    );
}

#[test]
fn e2e_check_file_to_file_same_size_diff_content_is_modified() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.bin");
    let b = dir.path().join("b.bin");
    fs::write(&a, b"AAAAAA").unwrap();
    fs::write(&b, b"BBBBBB").unwrap();

    let now = SystemTime::now();
    let ft = filetime::FileTime::from_system_time(now);
    filetime::set_file_mtime(&a, ft).unwrap();
    filetime::set_file_mtime(&b, ft).unwrap();

    let (_, stdout, _stderr) =
        run_bcmr(&["check", a.to_str().unwrap(), b.to_str().unwrap(), "--json"]);
    assert!(stdout.contains("\"in_sync\":false"), "got: {stdout}");
    assert!(
        stdout.contains("\"modified\":[{\"path\":\"a.bin\""),
        "got: {stdout}"
    );
}

#[test]
fn e2e_check_file_to_file_same_content_is_in_sync() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.bin");
    let b = dir.path().join("b.bin");
    fs::write(&a, b"hello world").unwrap();
    fs::write(&b, b"hello world").unwrap();

    let old = SystemTime::now() - Duration::from_secs(7200);
    let ft = filetime::FileTime::from_system_time(old);
    filetime::set_file_mtime(&b, ft).unwrap();

    let (ok, stdout, _stderr) =
        run_bcmr(&["check", a.to_str().unwrap(), b.to_str().unwrap(), "--json"]);
    assert!(ok, "expected exit 0, got: {stdout}");
    assert!(stdout.contains("\"in_sync\":true"), "got: {stdout}");
}

#[test]
fn e2e_check_file_to_file_dst_missing_is_added() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.bin");
    let b = dir.path().join("b.bin");
    fs::write(&a, b"content").unwrap();

    let (_, stdout, _stderr) =
        run_bcmr(&["check", a.to_str().unwrap(), b.to_str().unwrap(), "--json"]);
    assert!(stdout.contains("\"in_sync\":false"), "got: {stdout}");
    assert!(
        stdout.contains("\"added\":[{\"path\":\"a.bin\""),
        "got: {stdout}"
    );
    assert!(stdout.contains("\"modified\":0"), "got: {stdout}");
}

#[test]
fn e2e_check_dir_to_dir_size_match_drifted_mtime_is_in_sync() {
    let dir = tempfile::tempdir().unwrap();
    let src_dir = dir.path().join("src");
    let dst_parent = dir.path().join("dst");
    fs::create_dir(&src_dir).unwrap();
    fs::create_dir(&dst_parent).unwrap();
    let dst_mirror = dst_parent.join("src");
    fs::create_dir(&dst_mirror).unwrap();
    fs::write(src_dir.join("f.bin"), b"same content").unwrap();
    fs::write(dst_mirror.join("f.bin"), b"same content").unwrap();

    let old = SystemTime::now() - Duration::from_secs(3600);
    let ft = filetime::FileTime::from_system_time(old);
    filetime::set_file_mtime(dst_mirror.join("f.bin"), ft).unwrap();

    let (ok, stdout, _stderr) = run_bcmr(&[
        "check",
        "-r",
        src_dir.to_str().unwrap(),
        dst_parent.to_str().unwrap(),
        "--json",
    ]);
    assert!(ok, "expected exit 0, got: {stdout}");
    assert!(stdout.contains("\"in_sync\":true"), "got: {stdout}");
}

fn report(cwd: &std::path::Path, args: &[&str], code: i32) -> serde_json::Value {
    let out = Command::new(bcmr_bin())
        .current_dir(cwd)
        .args(["check", "--json"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["schema_version"], 1);
    result
}

#[test]
fn checksum_detects_equal_length_equal_mtime_edits_and_reports_assurance() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (tree, content) in [("src", "abc"), ("dst/src", "xyz")] {
        fs::create_dir_all(root.join(tree)).unwrap();
        let path = root.join(tree).join("data");
        fs::write(&path, content).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(12345678, 0)).unwrap();
    }
    let fast = report(root, &["-r", "src", "dst"], 0);
    assert_eq!(fast["summary"]["metadata_matches"], 1);
    assert_eq!(fast["summary"]["hashed_files"], 0);
    let full = report(root, &["-r", "--checksum", "src", "dst"], 1);
    assert_eq!(full["comparison"], "checksum");
    assert_eq!(full["summary"]["metadata_matches"], 0);
    assert_eq!(full["summary"]["hashed_files"], 1);
    assert_eq!(full["modified"][0]["path"], "data");
    report(root, &["-rV", "--no-hash", "src", "dst"], 2);
}

#[test]
fn check_does_not_equate_missing_or_wrong_type_with_empty() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    let result = report(root, &["-r", "src", "absent"], 1);
    assert_eq!(result["added"][0]["is_dir"], true);
    fs::create_dir_all(root.join("dst/src")).unwrap();
    fs::create_dir(root.join("src/dir")).unwrap();
    fs::write(root.join("dst/src/dir"), []).unwrap();
    fs::write(root.join("src/file"), []).unwrap();
    fs::create_dir(root.join("dst/src/file")).unwrap();
    let result = report(root, &["-r", "src", "dst"], 1);
    assert_eq!(result["summary"]["modified"], 2);
    assert_eq!(result["summary"]["hashed_files"], 0);
    assert_eq!(result["modified"][0]["path"], "dir");
    assert_eq!(result["modified"][1]["path"], "file");
}

#[test]
fn check_respects_explicit_contents_root_and_prunes_ignored_subtrees() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/cache")).unwrap();
    fs::create_dir(root.join("dst")).unwrap();
    fs::write(root.join("src/cache/skip"), b"x").unwrap();
    for file in ["src/data", "dst/data"] {
        fs::write(root.join(file), b"x").unwrap();
    }
    let result = report(root, &["-rV", "-e", "^cache$", "src/.", "dst"], 0);
    assert_eq!(result["summary"]["hashed_files"], 1);
    assert_eq!(result["in_sync"], true);
}

#[cfg(unix)]
#[test]
fn inaccessible_destination_is_an_error_not_a_difference() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("file"), b"data").unwrap();
    std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
    let result = report(root, &["file", "loop"], 2);
    assert_eq!(result["status"], "error");
    assert_eq!(result["in_sync"], false);
}

#[test]
fn exclusions_apply_to_source_names_even_when_the_target_parent_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in ["src", "mirror/src"] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("keep"), b"same").unwrap();
    }
    fs::write(root.join("mirror/src/extra"), b"different").unwrap();
    let result = report(root, &["-rV", "-e", "^mirror", "src", "mirror"], 1);
    assert_eq!(result["summary"]["hashed_files"], 1);
    assert_eq!(result["missing"][0]["path"], "extra");
    assert_eq!(result["summary"]["added"], 0);
}

#[test]
fn multi_source_differences_name_the_selected_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in ["one", "two"] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::create_dir_all(root.join("mirror").join(dir)).unwrap();
        fs::write(root.join(dir).join("same-name"), b"new").unwrap();
    }
    let result = report(root, &["-rV", "two", "one", "mirror"], 1);
    for (index, dir) in ["one", "two"].iter().enumerate() {
        assert_eq!(
            result["added"][index]["path"],
            std::path::Path::new(dir)
                .join("same-name")
                .to_str()
                .unwrap()
        );
    }
}
