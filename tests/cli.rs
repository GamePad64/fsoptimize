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

    Command::cargo_bin("fsdedup")
        .unwrap()
        .args(["scan", "--dry-run"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(contains("dry run").and(contains("would free")));

    assert_eq!(std::fs::read(&a).unwrap(), data);
    assert_eq!(std::fs::read(&b).unwrap(), data);
}

#[test]
fn real_run_deduplicates_and_keeps_content_intact() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let data = payload(4 << 20);
    let a = write(dir.path(), "a.bin", &data);
    let b = write(dir.path(), "b.bin", &data);

    Command::cargo_bin("fsdedup")
        .unwrap()
        .arg("scan")
        .arg(dir.path())
        .assert()
        .success()
        .stdout(contains("freed:"));

    assert_eq!(std::fs::read(&a).unwrap(), data);
    assert_eq!(std::fs::read(&b).unwrap(), data);
}
