//! Integration tests for update checks, `wtm upgrade`/`update`, and `wtm share`.

mod common;

use common::{stdout_str, TestRepo};
use predicates::prelude::*;

#[cfg(unix)]
fn path_with_prefix(dir: &std::path::Path) -> std::ffi::OsString {
    let mut dirs = vec![dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(dirs).expect("join PATH")
}

#[cfg(unix)]
#[test]
fn piped_json_and_quiet_commands_never_run_curl() {
    let repo = TestRepo::new();
    let fake_bin = repo.base().join("fake-bin");
    let marker = repo.base().join("curl-ran");
    std::fs::create_dir_all(&fake_bin).unwrap();
    common::write_executable_script(
        &fake_bin.join("curl"),
        &format!("#!/bin/sh\necho ran > '{}'\n", marker.display()),
    );
    let path_env = path_with_prefix(&fake_bin);

    for args in [
        &["list"][..],
        &["list", "--json"][..],
        &["--quiet", "list"][..],
    ] {
        repo.wtm()
            .env_remove("CI")
            .env_remove("WTM_NO_UPDATE_CHECK")
            .env("PATH", &path_env)
            .args(args)
            .assert()
            .success();
    }

    assert!(
        !marker.exists(),
        "fake curl must not run for piped, --json, or --quiet commands"
    );
}

#[cfg(unix)]
#[test]
fn share_in_pipe_prints_both_install_lines_and_never_touches_clipboard() {
    let repo = TestRepo::new();
    let fake_bin = repo.base().join("fake-bin");
    let marker = repo.base().join("clipboard-ran");
    std::fs::create_dir_all(&fake_bin).unwrap();
    let script = format!("#!/bin/sh\necho ran > '{}'\n", marker.display());
    for tool in ["pbcopy", "wl-copy", "xclip", "xsel"] {
        common::write_executable_script(&fake_bin.join(tool), &script);
    }
    let path_env = path_with_prefix(&fake_bin);

    let assert = repo
        .wtm()
        .env("PATH", &path_env)
        .arg("share")
        .assert()
        .success()
        .stderr(predicate::str::is_empty());

    let out = stdout_str(&assert);
    assert_eq!(out.trim_end_matches('\n'), wtm::commands::share::text());
    assert!(out.contains("wtm-installer.sh"));
    assert!(out.contains("wtm-installer.ps1"));
    assert!(
        !marker.exists(),
        "piped `wtm share` must not touch clipboard"
    );
}

#[test]
fn upgrade_and_update_report_cached_check_states() {
    let repo = TestRepo::new();
    let config_dir = repo.base().join("wtm-config");
    let check_file = config_dir.join("update-check");
    let cur = env!("CARGO_PKG_VERSION");

    // No update-check file yet.
    repo.wtm().arg("upgrade").assert().success().stdout(
        predicate::str::contains(format!("You have wtm {cur}.")).and(predicate::str::contains(
            "The desktop app updates separately:",
        )),
    );

    // Newer version cached.
    std::fs::write(
        &check_file,
        "https://github.com/codenameakshay/wtm-manager/releases/tag/v99.0.0\n",
    )
    .unwrap();
    for cmd in ["upgrade", "update"] {
        repo.wtm().arg(cmd).assert().success().stdout(
            predicate::str::contains(format!("wtm 99.0.0 is available. You have {cur}.")).and(
                predicate::str::contains("The desktop app updates separately:"),
            ),
        );
    }

    // Current version cached.
    std::fs::write(
        &check_file,
        format!("https://github.com/codenameakshay/wtm-manager/releases/tag/v{cur}\n"),
    )
    .unwrap();
    repo.wtm()
        .arg("upgrade")
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "wtm {cur} is the latest version we know of."
        )));

    // Garbage / escape sequence cached: ignored, never echoed.
    std::fs::write(
        &check_file,
        "https://github.com/codenameakshay/wtm-manager/releases/tag/v99.0.0\x1b[31m-evil",
    )
    .unwrap();
    repo.wtm().arg("upgrade").assert().success().stdout(
        predicate::str::contains(format!("You have wtm {cur}."))
            .and(predicate::str::contains("evil").not())
            .and(predicate::str::contains("\x1b").not()),
    );
}
