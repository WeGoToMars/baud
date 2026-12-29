use super::*;

/// `append_at` on `BAUD_CONFIG_FILE`, for the live tests.
fn append(p: &Profile) -> Result<PathBuf, String> {
    let path = config_path().ok_or("no config directory on this system")?;
    append_at(&path, p, |file| replace(file, &path))?;
    Ok(path)
}

/// Reads `text` and fails on its first problem.
fn parse(text: &str, base: Option<&Path>) -> Result<Vec<Profile>, String> {
    let (_, profiles, problems) = read(text, base)?;
    match problems.into_iter().next() {
        Some(problem) => Err(problem),
        None => Ok(profiles),
    }
}

const SAMPLE: &str = r#"
    [[connection]]
    name = "Acme lab"
    kind = "vcd"
    endpoint = "https://vcloud.example.edu"
    org = "Acme"
    user = "jdoe"
    vdc = "aaaaaaaa-0000-4000-8000-000000000009"

    [[connection]]
    kind = "vcd"
    endpoint = "https://other.example.edu/tenant/"
    org = "Lab"
    user = "lab-user"
    password_file = "/abs/password"
"#;

#[test]
fn parses_profiles() {
    let ps = parse(SAMPLE, Some(Path::new("/cfg/baud"))).unwrap();
    assert_eq!(ps.len(), 2);
    let a = &ps[0];
    assert_eq!(a.name, "Acme lab");
    assert_eq!(a.kind, PlatformKind::Vcd);
    assert_eq!(a.endpoint.as_str(), "https://vcloud.example.edu/");
    assert_eq!(a.user, "jdoe");
    assert_eq!(
        a.vdc.as_deref(),
        Some("aaaaaaaa-0000-4000-8000-000000000009")
    );
    assert_eq!(a.password, SecretSource::Keychain);
    assert_eq!(
        a.keychain_service(),
        "baud/vcd:jdoe@Acme@vcloud.example.edu:443"
    );
    let b = &ps[1];
    assert_eq!(b.name, "Lab @ other.example.edu");
    assert_eq!(b.endpoint.as_str(), "https://other.example.edu/tenant/");
    assert_eq!(b.user, "lab-user");
    assert_eq!(
        b.password,
        SecretSource::File(PathBuf::from("/abs/password"))
    );
    assert_ne!(a.id, b.id);
    // Ids survive a reload.
    assert_eq!(
        parse(SAMPLE, Some(Path::new("/cfg/baud"))).unwrap()[0].id,
        a.id
    );
}

#[test]
fn agent_typing_speed_is_saved_per_machine_and_connection() {
    use baud_core::{ObjectKind, ObjectRef};
    use console_typing::{Speed, save};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    std::fs::write(&path, SAMPLE).unwrap();
    let profiles = load_from(&path).profiles;
    let vm = ObjectRef::new(profiles[0].id, ObjectKind::Vm, "qemu/100");
    let other_vm = ObjectRef::new(profiles[0].id, ObjectKind::Vm, "qemu/101");
    let other_connection = ObjectRef::new(profiles[1].id, ObjectKind::Vm, "qemu/100");
    let set = |vm, speed| save(&path, vm, speed)().unwrap();

    set(&vm, Speed::Turbo);
    set(&other_vm, Speed::Fast);
    let loaded = load_from(&path);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert_eq!(loaded.profiles, profiles);
    assert_eq!(loaded.console_typing.speed(&vm), Speed::Turbo);
    assert_eq!(loaded.console_typing.speed(&other_vm), Speed::Fast);
    assert_eq!(
        loaded.console_typing.speed(&other_connection),
        Speed::Standard
    );

    set(&vm, Speed::Standard);
    let loaded = load_from(&path);
    assert_eq!(loaded.console_typing.speed(&vm), Speed::Standard);
    assert_eq!(loaded.console_typing.speed(&other_vm), Speed::Fast);
}

#[test]
fn rejects_bad_profiles() {
    let profile = |kind, body| format!("[[connection]]\nkind = \"{kind}\"\n{body}");
    for (kind, base, cases) in [
        (
            "vcd",
            "org = \"O\"\nendpoint = \"https://v/\"\n",
            &[
                (
                    "user = \"u\"\npassword = \"placeholder\"",
                    "don't go in this file",
                ),
                ("", "user"),
                (
                    "user = \"u\"\nuser_file = \"f\"",
                    "user_file is no longer read",
                ),
                (
                    "user = \"u\"\ncolor = \"red\"",
                    "unsupported profile fields",
                ),
                ("user = \"u\"\nfingerprint = \"ab\"", "SHA-256"),
            ][..],
        ),
        (
            "proxmox",
            "endpoint = \"https://pve/\"\n",
            &[
                ("token_id = \"t\"\nsecret = \"s\"", "don't go in this file"),
                (
                    "token_id = \"t\"\ntoken_secret = \"s\"",
                    "don't go in this file",
                ),
                ("token_id = \"baud\"", "user@realm!name"),
                ("user = \"root\"", "realm"),
                ("", "token_id or user is required"),
                ("token_id = \"a@pve!t\"\nuser = \"a@pve\"", "not both"),
                ("user = \"a@pve\"\norg = \"O\"", "doesn't apply"),
                ("user = \"a@pve\"\nfingerprint = \"12:34\"", "SHA-256"),
                (
                    "user = \"a@pve\"\npassword_file = \"a\"\nsecret_file = \"b\"",
                    "not both",
                ),
            ][..],
        ),
        (
            "vsphere",
            "endpoint = \"https://vc/\"\n",
            &[
                ("user = \"root\"\npassword = \"x\"", "don't go in this file"),
                ("", "user is required"),
                ("user = \"root\"\nuser_file = \"f\"", "user_file"),
                ("token_id = \"a@pve!t\"", "doesn't apply to vSphere"),
                ("user = \"root\"\nsecret_file = \"s\"", "doesn't apply"),
                ("user = \"root\"\norg = \"O\"", "doesn't apply"),
                ("user = \"root\"\nfingerprint = \"AA:BB\"", "SHA-256"),
            ][..],
        ),
    ] {
        for (extra, expected) in cases {
            let text = profile(kind, format!("{base}{extra}"));
            let error = parse(&text, None).expect_err("the profile is invalid");
            assert!(error.contains(expected), "{kind}: {extra:?}: {error}");
        }
    }

    for (kind, address, expected) in [
        ("vcd", "http://v/", "https"),
        ("vcd", "https://u:p@v/", "plain"),
        ("esx", "https://v/", "unsupported profile fields"),
    ] {
        let text = profile(
            kind,
            format!("org = \"O\"\nuser = \"u\"\nendpoint = \"{address}\""),
        );
        let error = parse(&text, None).unwrap_err();
        assert!(error.contains(expected), "{kind}: {error}");
    }
    let one = profile(
        "vcd",
        "org = \"O\"\nendpoint = \"https://v/\"\nuser = \"u\"\n".to_owned(),
    );
    assert!(parse(&one.repeat(2), None).unwrap_err().contains("twice"));
}

#[test]
fn config_errors_redact_untrusted_values() {
    for text in [
        SAMPLE.replace(
            "https://vcloud.example.edu",
            "https://user:marker-secret@vcloud.example.edu",
        ),
        SAMPLE.replace("kind = \"vcd\"", "kind = \"marker-secret\""),
        SAMPLE.replace("org = \"Acme\"", "org = \"marker-secret"),
        format!("{SAMPLE}marker-secret = false"),
    ] {
        assert!(!parse(&text, None).unwrap_err().contains("marker-secret"));
    }
}

#[test]
fn concurrent_adds_and_removals_preserve_the_other_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let add = |p: &Profile| append_at(&path, p, |file| replace(file, &path)).unwrap();
    let profiles: Vec<_> = (0..12)
        .map(|n| {
            let mut p = parse(SAMPLE, None).unwrap().remove(0);
            p.id = ConnectionId::new();
            p.password = SecretSource::File(dir.path().join(format!("password-{n}")));
            p
        })
        .collect();
    for p in &profiles[..6] {
        add(p);
    }
    std::thread::scope(|scope| {
        for p in &profiles[..3] {
            let path = &path;
            scope.spawn(move || remove_at(path, p).unwrap());
        }
        for p in &profiles[6..] {
            scope.spawn(|| add(p));
        }
    });
    let (_, loaded, _) = open(&path).unwrap();
    assert_eq!(loaded.len(), 9);
    assert!(profiles[3..].iter().all(|p| loaded.contains(p)));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
}

const COMMENTED: &str = r#"# My lab connections. Keep this comment.

[[connection]]
name = "A"
kind = "vcd"
endpoint = "https://a.example/"
org = "O"
user = "u"
password_file = "/s/a" # A's password

# The second one, also with a comment.
[[connection]]
name = "B"
kind = "vcd"
endpoint = "https://b.example/"
org = "O"
user = "u"
password_file = "/s/b"
"#;

/// What `load` makes of `text` in `dir`: the profiles and the problems.
fn loaded(text: &str, dir: &Path) -> (Vec<Profile>, Vec<String>) {
    let (_, profiles, problems) = read(text, Some(dir)).unwrap();
    (profiles, problems)
}

/// A new profile whose secret is in a file, so nothing reaches the keychain.
/// The root of a full path: Windows' has a drive.
const ROOT: &str = if cfg!(windows) { "C:/" } else { "/" };

fn new_profile(host: &str) -> Profile {
    let url = Url::parse(&format!("https://{host}/")).unwrap();
    let mut p = vcd_profile(host.into(), url, "O".into(), "u".into());
    p.password = SecretSource::File(format!("{ROOT}s/{host}").into());
    p
}

fn add_at(path: &Path, p: &Profile) -> Result<(), String> {
    append_at(path, p, |file| replace(file, path))
}

/// Trusting a renewed certificate pins it in place of the old one and changes nothing
/// else in the file, its comment included; Cloud Director connections take pins too. A profile
/// that no longer matches what's saved is refused.
#[test]
fn trusting_a_new_certificate_repins_the_saved_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let old = "ab".repeat(32);
    let text = format!(
        "# Lab\n[[connection]]\nkind = \"vcd\"\nendpoint = \"https://v/\"\norg = \"O\"\n\
         user = \"u\"\nfingerprint = \"{old}\" # pinned in May\n"
    );
    std::fs::write(&path, &text).unwrap();
    let (profiles, _) = loaded(&text, dir.path());
    assert_eq!(profiles[0].fingerprint.as_deref(), Some(old.as_str()));
    let new = "cd".repeat(32);
    repin_at(&path, &profiles[0], &new).unwrap();
    let after = std::fs::read_to_string(&path).unwrap();
    let shown = baud_net::display_fingerprint(&new);
    assert_eq!(after, text.replace(&old, &shown));
    let (again, _) = loaded(&after, dir.path());
    assert_eq!(again[0].fingerprint.as_deref(), Some(new.as_str()));
    assert!(repin_at(&path, &profiles[0], &new).is_err());
}

/// A rename changes only the entry's name. A new order moves each entry with the comment
/// right above it, and leaves the file's own comment at the top.
#[test]
fn renaming_and_reordering_keep_the_comments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let c = "[[connection]]\nname = \"C\"\nkind = \"proxmox\"\nendpoint = \"https://c.example/\"\nuser = \"u@pam\"\n";
    let text = format!("{COMMENTED}\n{c}");
    std::fs::write(&path, &text).unwrap();
    let (before, _) = loaded(&text, dir.path());
    let ids: Vec<_> = before.iter().map(|p| p.id).collect();

    arrange::rename(&path, ids[1], "Bee".into())().unwrap();
    arrange::arrange(&path, vec![ids[2], ids[0]])().unwrap();
    let after = std::fs::read_to_string(&path).unwrap();
    let (header, rest) = COMMENTED.split_once("[[connection]]").unwrap();
    let (a, b) = rest.split_once("\n# The second one").unwrap();
    let b = format!("# The second one{b}").replace("\"B\"", "\"Bee\"");
    assert_eq!(after, format!("{header}{c}\n[[connection]]{a}\n{b}"));
    let (profiles, problems) = loaded(&after, dir.path());
    assert!(problems.is_empty(), "{problems:?}");
    let names: Vec<_> = profiles.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["C", "A", "Bee"]);

    // The same order again leaves the file as it is.
    arrange::arrange(&path, vec![ids[2], ids[0], ids[1]])().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
}

/// A second entry with a loaded entry's id moves with it, right after it, so the id still
/// loads the same endpoint after a reorder.
#[test]
fn reordering_keeps_a_duplicate_behind_its_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let id = "aaaaaaaa-0000-4000-8000-000000000001";
    let entry = |name: &str, host: &str, id: &str| {
        format!(
            "[[connection]]\nname = \"{name}\"\nkind = \"proxmox\"\n\
             endpoint = \"https://{host}/\"\nuser = \"u@pam\"\n{id}\n"
        )
    };
    let text = [
        entry("A", "a.example", &format!("id = \"{id}\"")),
        entry("A2", "a2.example", &format!("id = \"{id}\"")),
        entry("B", "b.example", ""),
    ]
    .join("\n");
    std::fs::write(&path, &text).unwrap();
    let (before, _) = loaded(&text, dir.path());
    let ids: Vec<_> = before.iter().map(|p| p.id).collect();

    arrange::arrange(&path, vec![ids[1], ids[0]])().unwrap();
    let after = std::fs::read_to_string(&path).unwrap();
    let (profiles, _) = loaded(&after, dir.path());
    let names: Vec<_> = profiles.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["B", "A"]);
    let order: Vec<_> = after.lines().filter(|l| l.starts_with("name")).collect();
    assert_eq!(order, ["name = \"B\"", "name = \"A\"", "name = \"A2\""]);
}

/// A file baud can't read (not TOML; a `[connection]` table) is reported and never
/// overwritten: every edit refuses it.
#[test]
fn edits_leave_a_file_they_cant_read_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let (a, _) = loaded(COMMENTED, dir.path());
    for (text, problem) in [
        (
            format!("{COMMENTED}\n[[connection]\nname =\n"),
            "Invalid connections TOML at line 20",
        ),
        (
            "[connection] # one table, not a list\nname = \"A\"\n".into(),
            "Write each connection as a [[connection]] table",
        ),
    ] {
        std::fs::write(&path, &text).unwrap();
        // The message names the file: `BAUD_CONFIG_FILE` can put it anywhere.
        let problem = format!("{problem} ({})", path.display());
        assert_eq!(open(&path).unwrap_err(), problem);
        assert_eq!(
            add_at(&path, &new_profile("d.example")),
            Err(problem.clone())
        );
        assert_eq!(remove_at(&path, &a[0]), Err(problem));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
}

/// Two changes queued before either write runs go out in one write. When that write fails,
/// the second change's own write says so too, rather than that its change was saved.
#[test]
fn a_change_another_write_failed_to_make_isnt_reported_saved() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("not-a-folder");
    std::fs::write(&blocker, "").unwrap();
    let path = blocker.join(FILE_NAME);
    let first = write::save(&path, "mcp", "mode".into(), Some("full".into()));
    let second = write::save(&path, "mcp", "port".into(), Some(2290.into()));
    let failed = first().unwrap_err();
    assert_eq!(second(), Err(failed));
}

/// Saving through a symlinked connections file (say, from a dotfiles repo) keeps
/// the link and updates the file it points to.
#[cfg(unix)]
#[test]
fn saving_through_a_symlink_keeps_the_link() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("dotfiles").join("connections.toml");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, COMMENTED).unwrap();
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let link = config.join(FILE_NAME);
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let is_link = || std::fs::symlink_metadata(&link).unwrap().is_symlink();

    let d = new_profile("d.example");
    add_at(&link, &d).unwrap();
    assert!(is_link(), "adding replaced the link with a file");
    let (profiles, _) = loaded(&std::fs::read_to_string(&real).unwrap(), &config);
    assert_eq!(
        profiles.len(),
        3,
        "the linked file didn't get the new connection"
    );
    remove_at(&link, &profiles[0]).unwrap();
    assert!(is_link(), "removing replaced the link with a file");
    let (profiles, _) = loaded(&std::fs::read_to_string(&real).unwrap(), &config);
    assert_eq!(profiles.len(), 2);
    assert_eq!(
        std::fs::read_dir(&config).unwrap().count(),
        1,
        "a temp file was left"
    );
}

/// `user_file` is gone. An old file that uses it still loads: that entry is
/// reported and kept, and the others load and can be edited.
#[test]
fn an_old_file_with_user_file_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let old = format!(
        "{COMMENTED}\n[[connection]]\nkind = \"vcd\"\nendpoint = \"https://old.example/\"\norg = \"O\"\nuser_file = \"secrets/user\"\n"
    );
    std::fs::write(&path, &old).unwrap();
    let (profiles, problems) = loaded(&old, dir.path());
    assert_eq!(profiles.len(), 2);
    assert_eq!(
        problems,
        ["Skipped connection 3\nuser_file is no longer read; put the user name in user"]
    );
    remove_at(&path, &profiles[0]).unwrap();
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("user_file = \"secrets/user\"")
    );
}

#[test]
fn secrets_from_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pass"), "pa ss\n").unwrap();
    let text = "[[connection]]\nkind = \"vcd\"\nendpoint = \"https://v/\"\norg = \"O\"\nuser = \"jdoe\"\npassword_file = \"pass\"";
    let p = parse(text, Some(dir.path())).unwrap().remove(0);
    assert_eq!(p.secret().unwrap().expose_secret(), "pa ss");
    let missing = Profile {
        password: SecretSource::File(dir.path().join("nope")),
        ..p
    };
    assert!(matches!(missing.secret(), Err(Error::Auth(_))));
}

const FP: &str = "01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF";

/// With `BAUD_LIVE_LOG=<folder>`, a live test writes the window's log there (headless runs
/// don't log otherwise), to check what a real server's traffic leaves in it.
fn live_log() {
    if let Some(dir) = std::env::var_os("BAUD_LIVE_LOG") {
        crate::logging::install(dir.into()).expect("BAUD_LIVE_LOG folder");
    }
}

/// Opens a view-only console on `ep` and waits up to 20 s for it to connect and draw a frame,
/// then keeps it open for `BAUD_LIVE_CONSOLE_HOLD` seconds (ending early if it drops): its last
/// status and how many frames it drew.
fn live_console(
    rt: &tokio::runtime::Handle,
    ep: baud_core::ConsoleEndpoint,
) -> (baud_console::ConsoleStatus, u64) {
    use std::time::{Duration, Instant};

    use baud_console::ConsoleStatus::{Connected, Connecting};

    let session =
        baud_console::ConsoleSession::connect_on(rt, ep, baud_console::InputPolicy::ViewOnly);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let st = session.status();
        let drawn = session.frames();
        let waiting = matches!(st, Connecting) || (matches!(st, Connected { .. }) && drawn == 0);
        if !waiting || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let hold = std::env::var("BAUD_LIVE_CONSOLE_HOLD")
        .ok()
        .map_or(0, |s| s.parse().expect("BAUD_LIVE_CONSOLE_HOLD is seconds"));
    let until = Instant::now() + Duration::from_secs(hold);
    while Instant::now() < until && matches!(session.status(), Connected { .. }) {
        std::thread::sleep(Duration::from_millis(100));
    }
    (session.status(), session.frames())
}

/// Against the PVE lab, through `config` the way the app uses it: certificate check, a
/// wrong pin refused, a pinned token login with a file secret, saving to (and reading back
/// from) `BAUD_CONFIG_FILE`, the guest list, and a console that honors the pin.
///
/// `BAUD_CONFIG_FILE=<temp file> cargo test -p baud live_proxmox -- --ignored --nocapture`,
/// with `BAUD_PVE_URL` to go through a tunnel. Credentials come from the file `BAUD_PVE_ENV`
/// names (required); the secret is written to a private temp file, never printed, never put
/// in the keychain.
#[test]
#[ignore = "needs the PVE lab"]
fn live_proxmox_token_profile() {
    use baud_core::{PowerState, Trust};

    live_log();
    let cfg = std::env::var_os("BAUD_CONFIG_FILE").expect("set BAUD_CONFIG_FILE to a temp file");
    assert!(
        !Path::new(&cfg).exists(),
        "BAUD_CONFIG_FILE should be a fresh temp file"
    );
    let env_path = PathBuf::from(
        std::env::var_os("BAUD_PVE_ENV").expect("set BAUD_PVE_ENV to the Proxmox credentials file"),
    );
    let creds: std::collections::HashMap<String, String> = std::fs::read_to_string(&env_path)
        .expect("credentials file")
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| {
            (
                k.trim().to_owned(),
                v.trim().trim_matches(['"', '\'']).to_owned(),
            )
        })
        .collect();
    let url = std::env::var("BAUD_PVE_URL")
        .ok()
        .or_else(|| creds.get("PVE_URL").cloned())
        .expect("PVE_URL");
    let token_id = creds.get("PVE_TOKEN_ID").expect("PVE_TOKEN_ID").clone();
    assert!(
        token_id.starts_with("baud@pve!"),
        "expected the baud@pve token"
    );

    let dir = Path::new(&cfg)
        .parent()
        .expect("config dir")
        .join("pve-live-secret");
    std::fs::create_dir_all(&dir).unwrap();
    let secret_path = dir.join("token");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&secret_path).unwrap();
        f.write_all(
            creds
                .get("PVE_TOKEN_SECRET")
                .expect("PVE_TOKEN_SECRET")
                .as_bytes(),
        )
        .unwrap();
    }

    let engine = baud_engine::Engine::new();
    let rt = engine.runtime_handle();
    let mut p = proxmox_profile(
        "PVE lab (live test)".into(),
        endpoint(&url).unwrap(),
        Login::ApiToken,
        token_id,
    );
    p.password = SecretSource::File(secret_path.clone());

    let check = rt
        .block_on(baud_net::check_certificate(&p.endpoint))
        .expect("certificate check");
    let baud_net::CertCheck::Untrusted { fingerprint } = check else {
        panic!("the lab node's certificate is self-signed")
    };
    println!(
        "node certificate: {}",
        baud_net::display_fingerprint(&fingerprint)
    );

    let wrong = Profile {
        fingerprint: Some("00".repeat(32)),
        ..p.clone()
    };
    let err = rt
        .block_on(connect(wrong))
        .err()
        .expect("a wrong pin is refused");
    println!("wrong pin: {}", err.user_message());
    assert!(
        matches!(&err, Error::CertificateChanged { fingerprint: f } if *f == fingerprint),
        "{}",
        err.user_message()
    );
    let unpinned = rt
        .block_on(connect(p.clone()))
        .err()
        .expect("no pin, no public trust: refused");
    assert!(matches!(unpinned, Error::Tls(_)), "{unpinned}");

    p.fingerprint = Some(fingerprint.clone());
    append(&p).expect("saved");
    let loaded = load();
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let saved = loaded
        .profiles
        .into_iter()
        .find(|q| q.id == p.id)
        .expect("read back");
    assert_eq!(saved, p);

    let provider = rt.block_on(connect(saved)).expect("pinned token login");
    let vms = rt.block_on(provider.list_vms(false)).expect("list");
    let names: Vec<&str> = vms.iter().map(|v| v.name.as_str()).collect();
    println!("guests: {names:?}");
    for want in ["test-vm-noos", "test-vm-stopped", "test-ct-alpine"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }

    // A running guest's console carries the pin, and the viewer connects with it.
    let mut console = None;
    if let Some(vm) = vms.iter().find(|v| v.power == PowerState::On) {
        let ep = rt
            .block_on(provider.consoles().expect("consoles").open(&vm.r#ref))
            .expect("console");
        let baud_core::ConsoleEndpoint::Vnc { tls, .. } = &ep else {
            panic!("expected VNC")
        };
        assert_eq!(*tls, Trust::PinSha256(fingerprint.clone()));
        let (status, _) = live_console(&rt, ep);
        println!("console of {}: {status:?}", vm.name);
        console = Some(status);
    } else {
        println!("no running guest: console not checked");
    }
    // Logged out and cleaned up before a failed console check panics.
    let _ = rt.block_on(provider.logout());
    std::fs::remove_dir_all(&dir).unwrap();
    engine.shutdown();
    crate::logging::shutdown();
    if let Some(status) = console {
        assert!(
            matches!(status, baud_console::ConsoleStatus::Connected { .. }),
            "{status:?}"
        );
    }
}

#[test]
fn parses_vsphere_profiles() {
    let text = format!(
        r#"
        [[connection]]
        name = "Lab vCenter"
        kind = "vsphere"
        endpoint = "https://vcenter.lab"
        user = "administrator@vsphere.local"
        password_file = "vc-password"
        fingerprint = "{FP}"

        [[connection]]
        kind = "vsphere"
        endpoint = "https://esx1.lab:8443/ui/"
        user = "root"
        "#
    );
    let ps = parse(&text, Some(Path::new("/cfg/baud"))).unwrap();
    let a = &ps[0];
    assert_eq!(
        (a.kind, a.login, a.name.as_str()),
        (PlatformKind::Vsphere, Login::Password, "Lab vCenter")
    );
    assert_eq!(a.user, "administrator@vsphere.local");
    assert_eq!(
        a.password,
        SecretSource::File("/cfg/baud/vc-password".into())
    );
    assert_eq!(
        a.fingerprint.as_deref(),
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
    assert!(!a.wants_trust_check(), "pinned already");
    assert_eq!(
        a.keychain_service(),
        "baud/vsphere:administrator@vsphere.local@vcenter.lab"
    );
    let b = &ps[1];
    assert_eq!(b.name, "esx1.lab");
    assert_eq!(b.user, "root");
    assert_eq!(b.password, SecretSource::Keychain);
    assert!(b.wants_trust_check());
    assert_eq!(b.keychain_service(), "baud/vsphere:root@esx1.lab:8443");
    // The kind is part of the id: the same address and user under Proxmox is another connection.
    let url = Url::parse("https://vcenter.lab/").unwrap();
    let vs = vsphere_profile(
        "x".into(),
        url.clone(),
        "administrator@vsphere.local".into(),
    );
    let pve = proxmox_profile(
        "x".into(),
        url,
        Login::Password,
        "administrator@vsphere.local".into(),
    );
    assert_ne!(vs.id, pve.id);
    assert_eq!(
        vs.id,
        Profile {
            fingerprint: None,
            password: SecretSource::Keychain,
            name: "x".into(),
            ..a.clone()
        }
        .id
    );
}

/// Against govmomi's `vcsim`, through `config` the way the Add connection dialog uses it:
/// the certificate check (self-signed → prompt), a wrong pin refused, a pinned login with
/// a file password, saving to (and reading back from) `BAUD_CONFIG_FILE`, the VM list and,
/// on ESXi, the managing vCenter. Run vcsim with `-username`/`-password`, then:
///
/// `BAUD_CONFIG_FILE=<fresh temp file> BAUD_VSPHERE_URL=https://127.0.0.1:8989/
/// BAUD_VSPHERE_USER=… BAUD_VSPHERE_PASSWORD_FILE=<file> cargo test -p baud live_vsphere --
/// --ignored --nocapture`. Nothing touches the keychain.
#[test]
#[ignore = "needs vcsim or a vSphere lab"]
fn live_vsphere_profile() {
    live_log();
    let cfg = std::env::var_os("BAUD_CONFIG_FILE").expect("set BAUD_CONFIG_FILE to a temp file");
    assert!(
        !Path::new(&cfg).exists(),
        "BAUD_CONFIG_FILE should be a fresh temp file"
    );
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let url = var("BAUD_VSPHERE_URL");
    let user = var("BAUD_VSPHERE_USER");
    let password_file = PathBuf::from(var("BAUD_VSPHERE_PASSWORD_FILE"));

    let engine = baud_engine::Engine::new();
    let rt = engine.runtime_handle();
    let mut p = vsphere_profile("vSphere (live test)".into(), endpoint(&url).unwrap(), user);
    p.password = SecretSource::File(password_file);
    assert!(p.wants_trust_check());

    let baud_net::CertCheck::Untrusted { fingerprint } = rt
        .block_on(baud_net::check_certificate(&p.endpoint))
        .expect("certificate check")
    else {
        panic!("expected a self-signed certificate")
    };
    println!(
        "certificate: {}",
        baud_net::display_fingerprint(&fingerprint)
    );

    let wrong = Profile {
        fingerprint: Some("00".repeat(32)),
        ..p.clone()
    };
    let err = rt
        .block_on(connect(wrong))
        .err()
        .expect("a wrong pin is refused");
    println!("wrong pin: {}", err.user_message());
    assert!(
        matches!(err, Error::CertificateChanged { .. }),
        "{}",
        err.user_message()
    );
    let unpinned = rt
        .block_on(connect(p.clone()))
        .err()
        .expect("no pin, no public trust: refused");
    assert!(matches!(unpinned, Error::Tls(_)), "{unpinned}");

    p.fingerprint = Some(fingerprint);
    append(&p).expect("saved");
    let loaded = load();
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let saved = loaded
        .profiles
        .into_iter()
        .find(|q| q.id == p.id)
        .expect("read back");
    assert_eq!(saved, p);

    let provider = rt.block_on(connect(saved)).expect("pinned login");
    println!(
        "connected: {} ({})",
        provider.info().display_name,
        provider.info().product_version
    );
    let vms = rt.block_on(provider.list_vms(false)).expect("list");
    let names: Vec<&str> = vms.iter().map(|v| v.name.as_str()).collect();
    println!("VMs: {names:?}");
    println!(
        "managing vCenter: {:?}",
        managing_vcenter(provider.as_ref())
    );

    // A running VM's console names the certificate its ESXi host may present, and connects
    // over WebMKS (vcsim doesn't implement AcquireTicket, so Err there is expected).
    let mut console = None;
    if let Some(vm) = vms.iter().find(|v| v.power == baud_core::PowerState::On) {
        let consoles = provider.consoles().expect("consoles");
        match rt.block_on(consoles.open(&vm.r#ref)) {
            Ok(ep) => {
                let baud_core::ConsoleEndpoint::VmwareMks { tls, .. } = &ep else {
                    panic!("expected WebMKS")
                };
                println!("console of {}: WebMKS, TLS {tls:?}", vm.name);
                let (status, frames) = live_console(&rt, ep);
                println!("console of {}: {status:?}, frames={frames}", vm.name);
                console = Some((status, frames));
            }
            Err(e) => println!("console of {}: {}", vm.name, e.user_message()),
        }
    } else {
        println!("no running VM: console not checked");
    }
    // Logged out before a failed console check panics.
    let _ = rt.block_on(provider.logout());
    engine.shutdown();
    crate::logging::shutdown();
    if let Some((status, frames)) = console {
        assert!(
            matches!(status, baud_console::ConsoleStatus::Connected { .. }) && frames > 0,
            "{status:?}, frames={frames}"
        );
    }
}

/// A save goes through while another program reads the file, over and over, and leaves it a
/// normal file: Windows can refuse to replace an open one.
#[test]
fn a_save_goes_through_while_the_file_is_read() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    std::fs::write(&path, "").unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                _ = std::fs::read(&path);
            }
        });
        let saves = (0..100).map(|n| replace(stage(&path, &format!("# {n}\n"))?, &path));
        let result: Result<(), String> = saves.collect();
        done.store(true, Ordering::Relaxed);
        assert_eq!(result, Ok(()));
    });
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# 99\n");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const TEMPORARY: u32 = 0x100;
        let attributes = std::fs::metadata(&path).unwrap().file_attributes();
        assert_eq!(attributes & TEMPORARY, 0);
    }
}
