use super::*;
use std::io::Write;

fn parse(source: Source, filename: &str, text: &str) -> Report {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(filename);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    load(source, &[dir.path().to_path_buf()]).unwrap()
}

#[test]
fn finalshell_preserves_tree_and_continues_after_bad_records() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("export.json"), r#"[
        {"folder":true,"id":"a","name":"生产"},
        {"folder":true,"id":"b","parent_id":"a","name":"数据库"},
        {"name":"DB","host":"10.0.0.1","user_name":"admin","port":"2222","type":100,"parent_id":"b","password":"AAECAwQFBgcC5We+rle4Xg7YK6YzTXHH"},
        {"name":"RDP","host":"10.0.0.2","type":101},
        {"name":"Bad","host":"x","port":70000},
        {"name":"Key","host":"example.com","authentication":3,"secret_key_id":"key-id","password":"ignored"},
        {"name":"Unknown password","host":"example.net","password":"unsupported"}
    ]"#).unwrap();
    std::fs::write(dir.path().join("corrupt.json"), "{password:secret").unwrap();
    let r = load(Source::FinalShell, &[dir.path().to_path_buf()]).unwrap();
    assert_eq!(r.candidates.len(), 3);
    assert_eq!(r.skipped, 3);
    let s = &r.candidates[0].session;
    assert_eq!(
        (&*s.name, &*s.folder, s.port, &*s.username, &*s.password),
        ("DB", "生产/数据库", 2222, "admin", "迁移-test!")
    );
    assert!(!r.candidates[1].warnings.is_empty());
    assert!(r.candidates[1].session.private_key.is_empty());
    assert!(r.candidates[1].session.password.is_empty());
    assert!(!r.candidates[2].warnings.is_empty());
    assert!(r.warnings.iter().all(|w| !w.contains("secret")));
}

#[test]
fn finalshell_physical_folders_and_cycles_are_bounded() {
    let r = parse(
        Source::FinalShell,
        "Team/Prod/host_connect_config.json",
        r#"{"name":"节点","host":"host","user_name":"root"}"#,
    );
    assert_eq!(r.candidates[0].session.folder, "Team/Prod");
    let r = parse(
        Source::FinalShell,
        "export.json",
        r#"[
        {"folder":true,"id":"a","parent_id":"b","name":"A"},
        {"folder":true,"id":"b","parent_id":"a","name":"B"},
        {"host":"host","parent_id":"a"} ]"#,
    );
    assert_eq!(r.candidates.len(), 1);
    assert!(!r.candidates[0].warnings.is_empty());
}

#[test]
fn finalshell_folder_json_names_replace_directory_ids() {
    let dir = tempfile::tempdir().unwrap();
    let team = dir.path().join("opaque-id");
    std::fs::create_dir(&team).unwrap();
    std::fs::write(
        team.join("folder.json"),
        r#"{"id":"opaque-id","name":"生产"}"#,
    )
    .unwrap();
    std::fs::write(
        team.join("node_connect_config.json"),
        r#"{"host":"server"}"#,
    )
    .unwrap();
    let r = load(Source::FinalShell, &[dir.path().to_path_buf()]).unwrap();
    assert_eq!(r.candidates[0].session.folder, "生产");
}

#[test]
fn finalshell_zip_is_read_without_extracting_and_rejects_unsafe_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("export.zip");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    for (name, host) in [
        ("Team/node_connect_config.json", "server"),
        ("../outside.json", "outside"),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        write!(zip, "{{\"host\":\"{host}\",\"type\":100}}").unwrap();
    }
    zip.finish().unwrap();
    let r = load(Source::FinalShell, &[path]).unwrap();
    assert_eq!(r.candidates.len(), 1);
    assert_eq!(r.candidates[0].session.folder, "Team");
    assert!(!dir.path().join("Team").exists());
}

#[test]
fn openssh_respects_order_patterns_quotes_and_first_value() {
    let r = parse(
        Source::OpenSsh,
        "config",
        r#"
User global
Host prod alias
    HostName = "db.example.com" # comment
    User overridden
    Port=2222
    IdentityFile "~/keys/my key"
    ProxyJump bastion
Host !prod *
    ServerAliveInterval 15
Host *
    Port 22
Match exec "should never execute"
    HostName wrong
Include ignored/*
"#,
    );
    assert_eq!(r.candidates.len(), 2);
    for c in &r.candidates {
        assert_eq!(c.session.host, "db.example.com");
        assert_eq!(c.session.username, "global");
        assert_eq!(c.session.port, 2222);
        assert!(
            c.session.private_key.ends_with("keys\\my key")
                || c.session.private_key.ends_with("keys/my key")
        );
        assert!(!c.warnings.is_empty());
    }
    assert_eq!(r.candidates[0].session.keepalive, 15);
    assert_eq!(r.candidates[1].session.keepalive, 60);
    assert_eq!(r.warnings.len(), 2);
}

#[test]
fn xshell_utf16_and_securecrt_hex_port() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("中文.xsh");
    let text = "[CONNECTION]\r\nHost=server\r\nPort=2222\r\nProtocol=SSH\r\n[CONNECTION:AUTHENTICATION]\r\nUserName=admin\r\nUserKey=C:\\keys\\key.pem\r\n";
    let bytes: Vec<u8> = [0xff, 0xfe]
        .into_iter()
        .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    std::fs::write(&path, bytes).unwrap();
    let r = load(Source::Xshell, &[path]).unwrap();
    assert_eq!(r.candidates[0].session.name, "中文");
    assert_eq!(r.candidates[0].session.private_key, "C:\\keys\\key.pem");
    assert_eq!(r.candidates[0].session.username, "admin");
    let r = parse(Source::SecureCrt, "Team/server.ini", "S:\"Protocol Name\"=SSH2\nS:\"Hostname\"=host\nS:\"Username\"=user\nD:\"[SSH2] Port\"=000008ae\n");
    assert_eq!(r.candidates[0].session.port, 2222);
    assert_eq!(r.candidates[0].session.folder, "Team");
}

#[test]
fn putty_registry_decodes_names_and_escaped_paths() {
    let r = parse(
        Source::Putty,
        "sessions.reg",
        r#"Windows Registry Editor Version 5.00
[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\My%20server]
"HostName"="server"
"UserName"="admin"
"Protocol"="ssh"
"PortNumber"=dword:000008ae
"PublicKeyFile"="C:\\keys\\my.pem"
[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\telnet]
"HostName"="other"
"Protocol"="telnet"
"#,
    );
    assert_eq!(r.candidates.len(), 1);
    assert_eq!(r.candidates[0].session.name, "My server");
    assert_eq!(r.candidates[0].session.port, 2222);
    assert_eq!(r.candidates[0].session.private_key, "C:\\keys\\my.pem");
    assert_eq!(r.skipped, 1);
}

#[test]
fn mobaxterm_preserves_names_and_windterm_reads_target_user() {
    let r = parse(Source::MobaXterm, "export.mxtsessions", "[Bookmarks]\nSubRep=Team\\Prod\nImgNum=42\nMy DB=#109#0%db%2222%root%%#font\nmy db=#109#0%other%22%user%%#font\nRDP=#109#4%rdp%3389%user#font\n");
    assert_eq!(r.candidates.len(), 2);
    assert_eq!(r.candidates[0].session.name, "My DB");
    assert_eq!(r.candidates[0].session.folder, "Team/Prod");
    assert_eq!(r.candidates[0].session.port, 2222);
    let r = parse(
        Source::WindTerm,
        "user.sessions",
        r#"[
        {"session.protocol":"SSH","session.target":"root@2001:db8::1","session.port":2222,"session.label":"DB","session.group":"Team>Prod","ssh.identityFilePath":"key.pem"},
        {"session.protocol":"Telnet","session.target":"telnet"} ]"#,
    );
    assert_eq!(r.candidates.len(), 1);
    assert_eq!(r.candidates[0].session.host, "2001:db8::1");
    assert_eq!(r.candidates[0].session.username, "root");
    assert_eq!(r.candidates[0].session.folder, "Team/Prod");
}

#[test]
fn duplicate_import_is_idempotent_and_respects_password_setting() {
    let mut r = parse(
        Source::FinalShell,
        "export.json",
        r#"[
        {"host":"SERVER","user_name":"root","password":"JZOfi8VW8r4a23OW6XUy9A=="},
        {"host":"server","user_name":"root"},
        {"host":"server","user_name":"other"} ]"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::load_from(dir.path(), false);
    store.decline_encryption().unwrap();
    store.config.store_passwords = false;
    r.mark_duplicates(&store.sessions);
    assert_eq!(r.candidates.iter().filter(|c| c.selected).count(), 2);
    assert_eq!(r.apply(&mut store, true).unwrap(), 2);
    assert!(store.sessions.iter().all(|s| s.password.is_empty()));
    assert_eq!(r.apply(&mut store, true).unwrap(), 0);
    assert_eq!(Store::load_from(dir.path(), false).sessions.len(), 2);
}

#[test]
fn encrypted_store_uses_existing_vault_and_locked_store_rejects_import() {
    let r = parse(
        Source::FinalShell,
        "node.json",
        r#"{"host":"server","password":"JZOfi8VW8r4a23OW6XUy9A=="}"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::load_from(dir.path(), false);
    assert!(r.apply(&mut store, true).is_err());
    store.set_encryption("", Some("test-pass")).unwrap();
    store.config.store_passwords = true;
    assert_eq!(r.apply(&mut store, true).unwrap(), 1);
    assert!(
        !String::from_utf8_lossy(&std::fs::read(dir.path().join("sessions.toml")).unwrap())
            .contains("迁移-test!")
    );
    let mut reopened = Store::load_from(dir.path(), false);
    assert!(r.apply(&mut reopened, true).is_err());
    reopened.unlock("test-pass").unwrap();
    assert_eq!(reopened.sessions[0].password, "迁移-test!");
}

#[test]
fn save_failure_rolls_back_appended_sessions() {
    let r = parse(Source::FinalShell, "node.json", r#"{"host":"server"}"#);
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::load_from(dir.path(), false);
    store.decline_encryption().unwrap();
    std::fs::create_dir(dir.path().join("sessions.toml")).unwrap();
    assert!(r.apply(&mut store, false).is_err());
    assert!(store.sessions.is_empty());
}

#[test]
fn oversized_file_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node.json");
    std::fs::File::create(&path)
        .unwrap()
        .set_len(MAX_FILE + 1)
        .unwrap();
    assert!(load(Source::FinalShell, &[path]).is_err());
}
