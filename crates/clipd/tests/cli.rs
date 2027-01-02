use std::process::Command;

fn clipd(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_clipd"))
        .args(args)
        .output()
        .expect("failed to run clipd")
}

#[test]
fn version_flag_prints_version() {
    let out = clipd(&["--version"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "clipd 0.3.0\n");
}

#[test]
fn unknown_arg_prints_usage_and_fails() {
    let out = clipd(&["--bogus"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: clipd"));
}

#[test]
fn no_args_prints_usage_and_fails() {
    let out = clipd(&[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: clipd"));
}

#[cfg(unix)]
#[test]
fn non_unicode_arg_prints_usage_and_fails() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let out = Command::new(env!("CARGO_BIN_EXE_clipd"))
        .arg(OsStr::from_bytes(&[0xff, 0xfe]))
        .output()
        .expect("failed to run clipd");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: clipd"));
}

#[test]
fn send_without_code_prints_usage() {
    let out = clipd(&["send"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: clipd"));
}

#[test]
fn send_with_invalid_code_fails() {
    let out = clipd(&["send", "not-a-real-code"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid connection code"));
}

/// Runs clipd with its own empty config folder.
fn clipd_fresh(name: &str, args: &[&str]) -> std::process::Output {
    let home = std::env::temp_dir().join(format!("omnihand-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let out = Command::new(env!("CARGO_BIN_EXE_clipd"))
        .args(args)
        .env("OMNIHAND_HOME", &home)
        .output()
        .expect("failed to run clipd");
    let _ = std::fs::remove_dir_all(&home);
    out
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn pair_with_invalid_connection_code_fails() {
    let out = clipd_fresh("badcode", &["pair", "not-a-real-code", "123456"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("invalid connection code"));
}

#[test]
fn pair_code_must_be_six_digits() {
    let out = clipd_fresh("badpin", &["pair", "12345"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("6 digits"), "{}", stderr(&out));
}

#[test]
fn sync_without_paired_devices_explains_pairing() {
    let out = clipd_fresh("nopeers", &["sync"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("clipd pair"), "{}", stderr(&out));
}

#[test]
fn sync_with_passwords_flag_is_accepted_and_typos_are_not() {
    let out = clipd_fresh("nopeers-pw", &["sync", "--with-passwords"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("clipd pair"), "{}", stderr(&out));
    let out = clipd_fresh("typo-pw", &["sync", "--with-password"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "a typo must show usage, not sync without passwords"
    );
}

#[test]
fn devices_and_forget_on_empty_list() {
    let out = clipd_fresh("devices", &["devices"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("no paired devices"));
    let out = clipd_fresh("forget", &["forget", "MacBook"]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn usage_lists_sync() {
    let out = clipd(&["--bogus"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("clipd sync") && err.contains("clipd pair"));
}

#[test]
fn pair_flags_conflict_and_typos_show_usage() {
    for args in [
        &["pair", "--mine", "--others"][..],
        &["pair", "--mine", "--mine"][..],
        &["pair", "--other"][..],
    ] {
        let out = clipd_fresh("flagtypo", args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
        assert!(stderr(&out).starts_with("usage: clipd"));
    }
    // A flag does not change the other checks.
    let out = clipd_fresh("flagpin", &["pair", "--others", "12345"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("6 digits"), "{}", stderr(&out));
}

/// The joiner uses the host's connection code: finding the host by its UDP
/// broadcast is not what this checks, and CI runners do not reliably deliver it.
#[test]
fn pair_flags_set_the_owner() {
    check_pair_flags("owner", true);
}

/// The same, but the joiner finds the host through the UDP broadcast: run with
/// cargo test -p clipd -- --ignored
#[test]
#[ignore = "needs broadcast on the local network"]
fn pair_finds_the_host_on_this_network() {
    check_pair_flags("search", false);
}

/// Pairs two real `clipd` processes on this machine and checks what each
/// printed and saved. `by_code`: the joiner gets the host's connection code,
/// else it searches the local network.
fn check_pair_flags(name: &str, by_code: bool) {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let base = std::env::temp_dir().join(format!("omnihand-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (hdir, jdir) = (base.join("host"), base.join("join"));
    let mut host = Command::new(env!("CARGO_BIN_EXE_clipd"))
        .args(["pair", "--others"])
        .env("OMNIHAND_HOME", &hdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run clipd");
    let mut lines = BufReader::new(host.stdout.take().unwrap()).lines();
    let prefix = if by_code {
        "(not on the same network? run:  clipd pair "
    } else {
        "on the other device run:  clipd pair "
    };
    let code = loop {
        let line = lines
            .next()
            .expect("host ended before showing a code")
            .unwrap();
        if let Some(c) = line.strip_prefix(prefix) {
            break c.trim_end_matches(')').to_owned();
        }
    };
    // No flag and no terminal: the joiner stays unasked and says so.
    let join = Command::new(env!("CARGO_BIN_EXE_clipd"))
        .arg("pair")
        .args(code.split_whitespace())
        .env("OMNIHAND_HOME", &jdir)
        .stdin(Stdio::null())
        .output()
        .expect("failed to run clipd");
    let join_out = String::from_utf8_lossy(&join.stdout).into_owned();
    if !join.status.success() {
        // Else the host keeps waiting for its whole 5 minutes.
        let _ = host.kill();
    }
    let rest: Vec<String> = lines.map(|l| l.unwrap_or_default()).collect();
    let host_status = host.wait().unwrap();
    let trust = |d: &std::path::Path| std::fs::read_to_string(d.join("trust")).unwrap_or_default();
    let (host_trust, join_trust) = (trust(&hdir), trust(&jdir));
    let _ = std::fs::remove_dir_all(&base);
    assert!(join.status.success(), "{join_out} {}", stderr(&join));
    assert!(host_status.success(), "{rest:?}");
    assert!(
        host_trust.contains("owner=others auto=0 passwords=0"),
        "{host_trust}"
    );
    assert!(join_out.contains("stays private"), "{join_out}");
    assert!(
        join_trust.contains("owner=unasked auto=0 passwords=0"),
        "{join_trust}"
    );
}

/// Ruling (a): `clipd forget` marks each device it removed as forgotten, so an
/// older introduction from another device cannot bring it back.
#[test]
fn forget_marks_the_removed_devices_forgotten() {
    let home = std::env::temp_dir().join(format!("omnihand-cli-forgetmark-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let phone = iroh::SecretKey::from_bytes(&[7; 32]).public();
    let laptop = iroh::SecretKey::from_bytes(&[8; 32]).public();
    std::fs::write(
        home.join("paired-devices.txt"),
        format!("{phone} Phone\n{laptop} Laptop\n"),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_clipd"))
        .args(["forget", "phone"])
        .env("OMNIHAND_HOME", &home)
        .output()
        .expect("failed to run clipd");
    assert!(out.status.success(), "{}", stderr(&out));
    let trust = std::fs::read_to_string(home.join("trust")).unwrap_or_default();
    assert!(trust.contains(&format!("{phone} forgotten")), "{trust}");
    assert!(!trust.contains(&laptop.to_string()), "{trust}");
    let paired = std::fs::read_to_string(home.join("paired-devices.txt")).unwrap();
    assert!(!paired.contains(&phone.to_string()) && paired.contains("Laptop"));
    let _ = std::fs::remove_dir_all(&home);
}
