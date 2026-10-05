use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use std::io::Write;

fn test_root() -> std::path::PathBuf {
    std::env::var("FSDEDUP_TEST_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
}

fn write(dir: &std::path::Path, name: &str, data: &[u8]) -> std::path::PathBuf {
    let p = dir.join(name);
    let mut f = std::fs::File::create(&p).unwrap();
    f.write_all(data).unwrap();
    f.sync_all().unwrap();
    p
}

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Extracts the value following a width-formatted report label, e.g. for
/// `"freed:            7.0 MiB"` and `label = "freed:"` returns `"7.0 MiB"`.
/// `Stats::render` pads the label to a fixed column, so this trims that
/// padding instead of asserting on it.
fn report_value<'a>(stdout: &'a str, label: &str) -> &'a str {
    stdout
        .lines()
        .find_map(|line| line.trim_start().strip_prefix(label))
        .unwrap_or_else(|| panic!("no {label:?} line in report:\n{stdout}"))
        .trim()
}

/// The anchor count from the closing `index: N anchors over X` line.
fn index_anchors(stdout: &str) -> u64 {
    let line = stdout
        .lines()
        .find(|l| l.starts_with("index: "))
        .unwrap_or_else(|| panic!("no index: line in report:\n{stdout}"));
    line["index: ".len()..]
        .split_whitespace()
        .next()
        .unwrap_or_else(|| panic!("malformed index line: {line}"))
        .parse()
        .expect("anchor count is a number")
}

/// A hashfile path inside its own temporary directory — outside every
/// scanned fixture, so the walk never sees (and hashes) the database file
/// itself. The `TempDir` must stay bound for the test's duration.
fn hashfile() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let path = dir.path().join("h.db");
    (dir, path)
}

#[test]
fn help_lists_the_scan_subcommand() {
    Command::cargo_bin("fsdedup")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(contains("scan"));
}

#[test]
fn non_power_of_two_anchor_rate_is_rejected() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--anchor-rate", "30"])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(contains("power of two"));
}

#[test]
fn scan_requires_at_least_one_path() {
    Command::cargo_bin("fsdedup")
        .unwrap()
        .arg("scan")
        .assert()
        .failure();
}

#[test]
fn dry_run_reports_savings_without_touching_files() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let data = payload(4 << 20); // 4 МиБ
    let a = write(dir.path(), "a.bin", &data);
    let b = write(dir.path(), "b.bin", &data);

    let assert = Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--dry-run", "--jobs", "1"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(contains("dry run").and(contains("would free")));

    // The label alone proves nothing: `Stats::render` prints it
    // unconditionally, even when nothing was matched. Pin down the actual
    // figure — stable for a clean two-file duplicate pair — so a regression
    // that silently finds zero matches can't hide behind the label.
    // 7.0 MiB, not the naively-expected 4.0 MiB: `payload()` is periodic
    // with period 251, and gcd(4096, 251) == 1, so 4096-byte blocks recur
    // *within* each 4 MiB file too — not only across the two identical
    // files — and those intra-file repeats get deduplicated as well.
    //
    // jobs = 1: exact figure requires a deterministic claim order. The
    // conveyor hashes files in parallel without stalling on dedup, so at
    // higher jobs two identical files can split hash ownership and dedup
    // each other in both directions — every byte of both files ends up
    // covered once per file, and the figure drifts (7.0 → 8.0 and friends).
    // The figure here tests match *discovery*, not the scheduler; same
    // reasoning as `dry_run_prediction_matches_the_real_run` and
    // `dedup_race_with_multiple_jobs_stays_bounded` in the suites above.
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    assert_eq!(report_value(&stdout, "would free:"), "7.0 MiB");

    assert_eq!(std::fs::read(&a).unwrap(), data);
    assert_eq!(std::fs::read(&b).unwrap(), data);
}

#[test]
fn nonexistent_root_fails_the_run() {
    // Regression: `probe_dir` falls back to a non-directory root's parent so
    // that explicit file paths work (see the test below). That fallback also
    // kicked in for a root that does not exist at all — the probe then
    // succeeded against the parent, and the missing root just showed up as a
    // walk error while the process exited 0. For a tool people put in
    // scripts (`fsdedup scan /backups && echo ok`), a typo'd path silently
    // reading as success is exactly the failure mode this test guards
    // against.
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let missing = dir.path().join("does-not-exist.bin");

    Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--no-progress"])
        .arg(&missing)
        .assert()
        .failure()
        .stderr(contains(missing.display().to_string()));
}

#[test]
fn scanning_explicit_file_paths_succeeds() {
    // Regression for `probe_all` calling `tempfile::tempfile_in(root)` on a
    // file root: `scan --dry-run big1.img big2.img` is the most natural
    // cautious first use of the tool, and it used to fail the capability
    // probe with ENOTDIR before ever walking a single file. Passing two
    // explicit file paths (not a directory) is exactly the shape that
    // reproduced it.
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let data = payload(128 << 10); // above the default 64K --min-match
    let a = write(dir.path(), "a.bin", &data);
    let b = write(dir.path(), "b.bin", &data);

    Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--no-progress"])
        .arg(&a)
        .arg(&b)
        .assert()
        .success();
}

#[test]
fn real_run_deduplicates_and_keeps_content_intact() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let data = payload(4 << 20);
    let a = write(dir.path(), "a.bin", &data);
    let b = write(dir.path(), "b.bin", &data);

    let assert = Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--jobs", "1", "--dedup-jobs", "1"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(contains("freed:"));

    // Same reasoning as the dry-run test above: pin the actual figure, not
    // just the label, so a silent zero-matches regression can't pass.
    // jobs = 1 and --dedup-jobs = 1 for the same reason as there: the exact
    // figure is only deterministic when one worker claims hashes in walk
    // order — with parallel hashing, two identical files can split ownership
    // and dedup each other in both directions, double-counting per-file
    // coverage (and since --dedup-jobs, the dedup width defaults to the CPU
    // count, so pinning only --jobs would leave half the scheduler loose).
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    assert_eq!(report_value(&stdout, "freed:"), "7.0 MiB");

    assert_eq!(std::fs::read(&a).unwrap(), data);
    assert_eq!(std::fs::read(&b).unwrap(), data);
}

#[test]
fn second_run_with_hashfile_is_fully_warm() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let data = payload(1 << 20); // 1 MiB
    write(dir.path(), "a.bin", &data);
    write(dir.path(), "b.bin", &data);
    let (_hf_dir, hf) = hashfile();

    let first = Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--no-progress"])
        .arg("--hashfile")
        .arg(&hf)
        .arg(dir.path())
        .assert()
        .success();

    // The second run's warmness means nothing unless the first actually
    // built an index.
    let stdout = String::from_utf8_lossy(&first.get_output().stdout);
    assert!(
        index_anchors(&stdout) > 0,
        "first run indexed no anchors:\n{stdout}"
    );

    let second = Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--no-progress"])
        .arg("--hashfile")
        .arg(&hf)
        .arg(dir.path())
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&second.get_output().stdout);
    assert_eq!(
        report_value(&stdout, "files scanned:"),
        "0",
        "the second run must not re-read any content:\n{stdout}"
    );
    assert!(
        stdout.contains("skipped (unchanged): 2 files"),
        "both files are unchanged, both must be reported warm:\n{stdout}"
    );
}

#[test]
fn scan_only_then_dedupe_only_equals_fused() {
    let mk = |dir: &std::path::Path| {
        let data = payload(1 << 20);
        write(dir, "a.bin", &data);
        write(dir, "b.bin", &data);
    };
    let fused_dir = tempfile::tempdir_in(test_root()).unwrap();
    let phased_dir = tempfile::tempdir_in(test_root()).unwrap();
    mk(fused_dir.path());
    mk(phased_dir.path());
    let (_fused_hf_dir, fused_hf) = hashfile();
    let (_phased_hf_dir, phased_hf) = hashfile();

    // jobs = 1 and --dedup-jobs 1 pin the claim and execution order, the
    // same way they do for the exact-figure assertions above — the two
    // totals must be directly comparable.
    let fused = Command::cargo_bin("fsdedup")
        .unwrap()
        .args([
            "scan",
            "--no-progress",
            "--jobs",
            "1",
            "--dedup-jobs",
            "1",
        ])
        .arg("--hashfile")
        .arg(&fused_hf)
        .arg(fused_dir.path())
        .assert()
        .success();
    let fused_out = String::from_utf8_lossy(&fused.get_output().stdout).into_owned();

    Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--scan-only", "--no-progress", "--jobs", "1"])
        .arg("--hashfile")
        .arg(&phased_hf)
        .arg(phased_dir.path())
        .assert()
        .success();

    // No PATHS: the dedupe-only run takes its inventory from the hashfile.
    let phased = Command::cargo_bin("fsdedup")
        .unwrap()
        .args([
            "scan",
            "--dedupe-only",
            "--no-progress",
            "--dedup-jobs",
            "1",
        ])
        .arg("--hashfile")
        .arg(&phased_hf)
        .assert()
        .success();
    let phased_out = String::from_utf8_lossy(&phased.get_output().stdout).into_owned();

    assert_eq!(
        report_value(&fused_out, "freed:"),
        report_value(&phased_out, "freed:"),
        "the phased run freed a different amount than the fused one:\n\
         fused:\n{fused_out}\nphased:\n{phased_out}"
    );
}

#[test]
fn dedupe_only_without_hashfile_fails() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--dedupe-only", "--no-progress"])
        .arg(dir.path())
        .assert()
        .code(1)
        .stderr(contains("--hashfile"));
}

#[test]
fn param_mismatch_is_refused_before_any_work() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    write(dir.path(), "a.bin", &payload(1 << 20));
    let (_hf_dir, hf) = hashfile();

    Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--no-progress"])
        .arg("--hashfile")
        .arg(&hf)
        .arg(dir.path())
        .assert()
        .success();

    // A different --anchor-rate is a different index: the run must be
    // refused on the stored fingerprint, before a single file is read.
    let refused = Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--no-progress", "--anchor-rate", "8"])
        .arg("--hashfile")
        .arg(&hf)
        .arg(dir.path())
        .assert()
        .code(1)
        .stderr(contains("dedup.params"));

    let stdout = String::from_utf8_lossy(&refused.get_output().stdout);
    assert!(
        !stdout.contains("files scanned:"),
        "the run must be refused before any work, not after:\n{stdout}"
    );
}

#[test]
fn corrupt_hashfile_fails_with_clear_error() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let (_hf_dir, hf) = hashfile();
    std::fs::write(&hf, b"not a database").unwrap();

    let run = Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--no-progress"])
        .arg("--hashfile")
        .arg(&hf)
        .arg(dir.path())
        .assert()
        .code(1);

    // Spec §8: SQLite failures are fatal with the hashfile named — never a
    // panic with a backtrace, and never a silently shortened run.
    let stderr = String::from_utf8_lossy(&run.get_output().stderr).into_owned();
    assert!(
        stderr.contains(hf.to_str().unwrap()),
        "the error must name the hashfile:\n{stderr}"
    );
    assert!(stderr.contains("not a database"), "{stderr}");
    assert!(
        !stderr.contains("panicked"),
        "a corrupt hashfile must fail cleanly, not panic:\n{stderr}"
    );
}

#[test]
fn all_warm_run_reports_zero_work_and_exits_zero() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    // One lone file: above the default --min-match so the first run really
    // hashes it, and with no duplicate in sight, so the second run has no
    // dedup work to hide behind.
    write(dir.path(), "a.bin", &payload(128 << 10));
    let (_hf_dir, hf) = hashfile();

    Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--no-progress"])
        .arg("--hashfile")
        .arg(&hf)
        .arg(dir.path())
        .assert()
        .success();

    let second = Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--no-progress"])
        .arg("--hashfile")
        .arg(&hf)
        .arg(dir.path())
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&second.get_output().stdout);
    assert_eq!(
        report_value(&stdout, "files scanned:"),
        "0",
        "the file is unchanged, nothing may be re-read:\n{stdout}"
    );
    assert_eq!(
        report_value(&stdout, "deduped:"),
        "0",
        "a single file has nothing to deduplicate:\n{stdout}"
    );
}
