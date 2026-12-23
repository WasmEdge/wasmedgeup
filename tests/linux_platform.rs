#![cfg(target_os = "linux")]

use std::{fs, path::Path, process::Command};
use wasmedgeup::constants::LINUX_BUILD_MARKER;

fn run(home: &Path, args: &[&str], success: bool) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_wasmedgeup"))
        .env("HOME", home)
        .env("SHELL", "/bin/bash")
        .args(args)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.success(), success, "{args:?}: {text}");
    text
}

#[test]
fn legacy_runtime_can_be_listed_and_removed_but_never_guessed() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let root = home.join(".wasmedge/versions/0.14.1");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("bin/wasmedge"), b"legacy").unwrap();
    fs::write(root.join(".wasmedgeup-linux-build"), "ubuntu\n").unwrap();

    assert!(run(home, &["list"], true).contains("0.14.1 (legacy installation)"));
    for args in [
        &["plugin", "list"][..],
        &["plugin", "list", "--runtime", "0.14.1"],
        &["plugin", "install", "wasi_crypto", "--no-verify"],
        &["install", "0.14.1", "--os", "ubuntu"],
        &["install", "0.14.1", "--os", "darwin"],
    ] {
        assert!(run(home, args, false).contains("no valid platform record"));
    }
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    assert_eq!(fs::read(root.join("bin/wasmedge")).unwrap(), b"legacy");
    run(home, &["remove", "0.14.1"], true);
    assert!(!root.exists());
}

#[test]
fn platform_and_version_conflicts_do_not_modify_the_runtime() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let root = home.join(".wasmedge/versions/0.17.2");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("bin/wasmedge"), b"runtime").unwrap();
    let key = "manylinux_2_28_aarch64\n";
    fs::write(root.join(LINUX_BUILD_MARKER), key).unwrap();

    for flag in [["--os", "ubuntu"], ["--arch", "x86_64"]] {
        let args = ["install", "0.17.2", flag[0], flag[1]];
        assert!(run(home, &args, false).contains("is installed for manylinux_2_28_aarch64"));
    }
    let batch = ["plugin", "install", "wasi_crypto", "wasmedge_zlib@0.18.1"];
    assert!(run(home, &batch, false).contains("must match runtime 0.17.2"));

    let lock = fs::File::open(&root).unwrap();
    lock.try_lock().unwrap();
    for args in [
        &["plugin", "install", "wasi_crypto"][..],
        &["plugin", "remove", "wasi_crypto"],
        &["remove", "0.17.2"],
    ] {
        assert!(run(home, args, false).contains("Another operation"));
    }
    assert_eq!(
        fs::read_to_string(root.join(LINUX_BUILD_MARKER)).unwrap(),
        key
    );
    assert!(!root.join("plugin").exists());
}

#[test]
fn busy_versions_block_activation_and_removal_before_any_mutation() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".wasmedge");
    let versions = root.join("versions");
    for tag in ["0.17.2", "0.18.1"] {
        let bin = versions.join(tag).join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("wasmedge"), tag).unwrap();
    }
    run(home.path(), &["use", "0.17.2"], true);
    // Test both positions without relying on filesystem enumeration order.
    for tag in ["0.17.2", "0.18.1"] {
        let lock = fs::File::open(versions.join(tag)).unwrap();
        lock.try_lock().unwrap();
        for args in [["use", tag], ["remove", "--all"]] {
            assert!(run(home.path(), &args, false).contains("Another operation"));
        }
        assert_eq!(
            fs::read_to_string(root.join("bin/wasmedge")).unwrap(),
            "0.17.2"
        );
        assert!(versions.join("0.18.1/bin/wasmedge").exists());
    }
    let lock = fs::File::open(&root).unwrap();
    lock.try_lock().unwrap();
    for args in [["use", "0.18.1"], ["remove", "0.17.2"], ["remove", "--all"]] {
        assert!(run(home.path(), &args, false).contains("Another operation"));
    }
    assert_eq!(
        fs::read_to_string(root.join("bin/wasmedge")).unwrap(),
        "0.17.2"
    );
    drop(lock);
    run(home.path(), &["remove", "--all"], true);
    assert!(!root.exists());
}
