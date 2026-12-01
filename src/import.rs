//! Read-only migration of SSH connection settings. Parsing never connects,
//! executes directives, or writes to the source directory.

use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use serde_json::Value;

use crate::{
    config::{Protocol, Session, Store},
    t,
};

mod discovery;
mod finalshell;
pub use discovery::{discover, load_locations, Location};
#[cfg(test)]
mod tests;

const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_TOTAL: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 10_000;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    FinalShell,
    OpenSsh,
    Xshell,
    Putty,
    MobaXterm,
    WindTerm,
    SecureCrt,
}

impl Source {
    pub const ALL: [Self; 7] = [
        Self::FinalShell,
        Self::OpenSsh,
        Self::Xshell,
        Self::Putty,
        Self::MobaXterm,
        Self::WindTerm,
        Self::SecureCrt,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::FinalShell => "FinalShell",
            Self::OpenSsh => "OpenSSH",
            Self::Xshell => "Xshell",
            Self::Putty => "PuTTY",
            Self::MobaXterm => "MobaXterm",
            Self::WindTerm => "WindTerm",
            Self::SecureCrt => "SecureCRT",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::FinalShell => t!("Select FinalShell conn, exported JSON files, or an exported ZIP. Common location: %LOCALAPPDATA%/finalshell/conn or ~/.finalshell/conn."),
            Self::OpenSsh => t!("Select ~/.ssh/config. Include, Match, proxies and commands require manual configuration."),
            Self::Xshell => t!("Select .xsh files or the Xshell Sessions directory."),
            Self::Putty => t!("Select a .reg export of HKEY_CURRENT_USER/Software/SimonTatham/PuTTY/Sessions."),
            Self::MobaXterm => t!("Select MobaXterm.ini or an exported .mxtsessions file."),
            Self::WindTerm => t!("Select profiles/default.v10/terminal/user.sessions."),
            Self::SecureCrt => t!("Select SecureCRT .ini files or the Sessions directory."),
        }
    }

    fn accepts(self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match self {
            Self::FinalShell => matches!(ext.as_str(), "json" | "zip"),
            Self::OpenSsh => {
                path.file_name().is_some_and(|s| s == "config")
                    || matches!(ext.as_str(), "config" | "conf" | "txt")
            }
            Self::Xshell => ext == "xsh",
            Self::Putty => ext == "reg",
            Self::MobaXterm => matches!(ext.as_str(), "ini" | "mxtsessions" | "moba"),
            Self::WindTerm => matches!(ext.as_str(), "sessions" | "json"),
            Self::SecureCrt => ext == "ini",
        }
    }
}

pub struct Candidate {
    pub session: Session,
    pub selected: bool,
    pub duplicate: bool,
    pub warnings: Vec<String>,
}

#[derive(Default)]
pub struct Report {
    pub candidates: Vec<Candidate>,
    pub warnings: Vec<String>,
    pub skipped: usize,
}

impl Report {
    fn add(&mut self, mut session: Session, warnings: Vec<String>) {
        if self.candidates.len() >= MAX_FILES {
            if self.candidates.len() == MAX_FILES
                && !self
                    .warnings
                    .iter()
                    .any(|s| s == t!("Too many connections; only the first 10000 are shown."))
            {
                self.warnings
                    .push(t!("Too many connections; only the first 10000 are shown.").into());
            }
            self.skipped += 1;
            return;
        }
        session.host = session.host.trim().to_string();
        if session.host.is_empty()
            || session.host.chars().any(char::is_whitespace)
            || session.port == 0
        {
            self.skipped += 1;
            self.warnings
                .push(t!("Skipped a connection with an invalid host or port.").into());
            return;
        }
        if session.name.trim().is_empty() {
            session.name = session.host.clone();
        }
        session.folder = normalize_folder(&session.folder);
        self.candidates.push(Candidate {
            session,
            selected: true,
            duplicate: false,
            warnings,
        });
    }

    pub fn mark_duplicates(&mut self, existing: &[Session]) {
        self.refresh_duplicates(existing);
        for candidate in &mut self.candidates {
            candidate.selected = !candidate.duplicate;
        }
    }

    pub fn refresh_duplicates(&mut self, existing: &[Session]) {
        let mut seen = existing
            .iter()
            .map(connection_key)
            .collect::<std::collections::BTreeSet<_>>();
        for candidate in &mut self.candidates {
            candidate.duplicate = !seen.insert(connection_key(&candidate.session));
            if candidate.duplicate {
                candidate.selected = false;
            }
        }
    }

    /// Append selected, new endpoints and commit through the existing vault.
    /// Keep the preview and memory unchanged if persistence fails.
    pub fn apply(&self, store: &mut Store, passwords: bool) -> Result<usize> {
        ensure!(
            store.sessions_writable(),
            t!("Unlock saved sessions or resolve the storage error before importing.")
        );
        ensure!(
            !store.session_encryption_undecided(),
            t!("Choose how to store new sessions on this computer before applying.")
        );
        let original_len = store.sessions.len();
        let mut seen = store
            .sessions
            .iter()
            .map(connection_key)
            .collect::<std::collections::BTreeSet<_>>();
        for candidate in self.candidates.iter().filter(|c| c.selected) {
            if !seen.insert(connection_key(&candidate.session)) {
                continue;
            }
            let mut session = candidate.session.clone();
            if !passwords || !store.config.store_passwords {
                session.password.clear();
            }
            store.sessions.push(session);
        }
        if let Err(error) = store.save() {
            store.sessions.truncate(original_len);
            return Err(error);
        }
        Ok(store.sessions.len() - original_len)
    }
}

fn connection_key(s: &Session) -> (&'static str, String, u16, String) {
    (
        s.protocol.label(),
        s.host.to_ascii_lowercase(),
        s.port,
        s.username.clone(),
    )
}

struct Document {
    path: PathBuf,
    text: String,
}

/// Files are bounded and symlinks skipped, including when scanning directories.
pub fn load(source: Source, paths: &[PathBuf]) -> Result<Report> {
    let mut documents = Vec::new();
    let mut report = Report::default();
    let mut total = 0;
    let mut count = 0;
    for path in paths {
        let root = if path.is_dir() {
            path.as_path()
        } else {
            path.parent().unwrap_or(Path::new(""))
        };
        collect(
            source,
            path,
            root,
            &mut documents,
            &mut report,
            &mut total,
            &mut count,
            0,
        )?;
    }
    if source == Source::FinalShell {
        finalshell::parse(&documents, &mut report);
    } else {
        for doc in &documents {
            let result = match source {
                Source::OpenSsh => parse_openssh(doc, &mut report),
                Source::Xshell | Source::SecureCrt => parse_session_ini(source, doc, &mut report),
                Source::Putty => parse_putty(doc, &mut report),
                Source::MobaXterm => parse_moba(doc, &mut report),
                Source::WindTerm => parse_windterm(doc, &mut report),
                Source::FinalShell => unreachable!(),
            };
            if result.is_err() {
                report.skipped += 1;
                report.warnings.push(t!(
                    "Could not parse configuration file: {0}",
                    doc.path.display()
                ));
            }
        }
    }
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn collect(
    source: Source,
    path: &Path,
    root: &Path,
    docs: &mut Vec<Document>,
    report: &mut Report,
    total: &mut u64,
    count: &mut usize,
    depth: usize,
) -> Result<()> {
    ensure!(depth < 64, t!("Import directory nesting is too deep."));
    let meta = std::fs::symlink_metadata(path).context(t!("Cannot read import path"))?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    *count += 1;
    ensure!(*count <= MAX_FILES, t!("Too many files in the import."));
    if meta.is_dir() {
        let mut entries = std::fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            collect(
                source,
                &entry.path(),
                root,
                docs,
                report,
                total,
                count,
                depth + 1,
            )?;
        }
    } else if meta.is_file() && (depth == 0 || source.accepts(path)) {
        let relative = path.strip_prefix(root).unwrap_or(path).to_path_buf();
        if source == Source::FinalShell
            && path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("zip"))
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)
                .context(t!("Invalid FinalShell ZIP archive"))?;
            ensure!(
                zip.len() + *count <= MAX_FILES,
                t!("Too many files in the import.")
            );
            for i in 0..zip.len() {
                let mut file = zip.by_index(i)?;
                if !file.is_file() || file.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
                    continue;
                }
                let Some(name) = file.enclosed_name() else {
                    continue;
                };
                if name
                    .extension()
                    .is_none_or(|s| !s.eq_ignore_ascii_case("json"))
                {
                    continue;
                }
                let name = name.to_path_buf();
                let bytes = bounded_read(&mut file, total)?;
                docs.push(Document {
                    path: name,
                    text: decode_text(&bytes)?,
                });
            }
            *count += zip.len();
        } else {
            let bytes = match bounded_read(std::fs::File::open(path)?, total) {
                Ok(bytes) => bytes,
                Err(e) => return Err(e.context(relative.display().to_string())),
            };
            match decode_text(&bytes) {
                Ok(text) => docs.push(Document {
                    path: relative,
                    text,
                }),
                Err(_) => {
                    report.skipped += 1;
                    report
                        .warnings
                        .push(t!("Unsupported text encoding: {0}", relative.display()));
                }
            }
        }
    }
    Ok(())
}

fn bounded_read(reader: impl Read, total: &mut u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    *total += bytes.len() as u64;
    ensure!(
        bytes.len() as u64 <= MAX_FILE && *total <= MAX_TOTAL,
        t!("Import exceeds the size limit (4 MiB per file, 64 MiB total).")
    );
    Ok(bytes)
}

fn decode_text(bytes: &[u8]) -> Result<String> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        ensure!(bytes.len().is_multiple_of(2), "Invalid UTF-16");
        let le = bytes[0] == 0xff;
        let words: Vec<_> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        return String::from_utf16(&words).context("Invalid UTF-16");
    }
    Ok(std::str::from_utf8(bytes)?
        .trim_start_matches('\u{feff}')
        .to_string())
}

fn normalize_folder(s: &str) -> String {
    s.replace('\\', "/")
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect::<Vec<_>>()
        .join("/")
}

fn folder(doc: &Document) -> String {
    normalize_folder(&doc.path.parent().unwrap_or(Path::new("")).to_string_lossy())
}

fn session(name: &str, host: &str, user: &str) -> Session {
    Session {
        name: name.into(),
        host: host.into(),
        username: user.into(),
        ..Session::new(Protocol::Ssh)
    }
}

fn port(value: &str) -> Result<u16> {
    if value.is_empty() {
        return Ok(22);
    }
    let port = value.parse::<u16>()?;
    ensure!(port > 0, "Invalid port");
    Ok(port)
}

type Ini = Vec<(String, BTreeMap<String, String>)>;
fn ini(text: &str) -> Ini {
    ini_case(text, true)
}

fn ini_case(text: &str, lowercase_keys: bool) -> Ini {
    let mut sections = vec![(String::new(), BTreeMap::new())];
    for line in text.lines().map(str::trim) {
        if line.starts_with([';', '#']) || line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            sections.push((line[1..line.len() - 1].to_string(), BTreeMap::new()));
        } else if let Some((key, value)) = line.split_once('=') {
            let key = if lowercase_keys {
                key.trim().to_ascii_lowercase()
            } else {
                key.trim().to_string()
            };
            sections
                .last_mut()
                .unwrap()
                .1
                .insert(key, value.trim().to_string());
        }
    }
    sections
}

fn value<'a>(map: &'a BTreeMap<String, String>, key: &str) -> &'a str {
    map.get(key).map(String::as_str).unwrap_or("")
}

fn parse_session_ini(source: Source, doc: &Document, report: &mut Report) -> Result<()> {
    let mut map = BTreeMap::new();
    for (_, section) in ini(&doc.text) {
        map.extend(section);
    }
    let crt = source == Source::SecureCrt;
    let get = |key: &str| {
        let raw = value(&map, key);
        raw.strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(raw)
    };
    let proto = get(if crt {
        "s:\"protocol name\""
    } else {
        "protocol"
    });
    if !proto.is_empty() && !proto.to_ascii_lowercase().starts_with("ssh") {
        report.skipped += 1;
        return Ok(());
    }
    let host = get(if crt { "s:\"hostname\"" } else { "host" });
    ensure!(!host.is_empty(), "Missing host");
    let name = doc.path.file_stem().unwrap_or_default().to_string_lossy();
    let mut s = session(
        &name,
        host,
        get(if crt { "s:\"username\"" } else { "username" }),
    );
    s.folder = folder(doc);
    let raw_port = get(if crt { "d:\"[ssh2] port\"" } else { "port" });
    s.port = if crt && !raw_port.is_empty() {
        u16::from_str_radix(raw_port, 16)?
    } else {
        port(raw_port)?
    };
    s.private_key = get(if crt {
        "s:\"identity filename v2\""
    } else {
        "userkey"
    })
    .into();
    report.add(
        s,
        vec![t!("Passwords, proxies and advanced settings must be configured manually.").into()],
    );
    Ok(())
}

fn reg_string(raw: &str) -> String {
    let mut output = String::new();
    let mut chars = raw.trim_matches('"').chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                output.push(next);
            }
        } else {
            output.push(c);
        }
    }
    output
}

fn parse_putty(doc: &Document, report: &mut Report) -> Result<()> {
    for (section, map) in ini(&doc.text) {
        let lower = section.to_ascii_lowercase();
        let marker = "\\software\\simontatham\\putty\\sessions\\";
        let Some(offset) = lower.find(marker) else {
            continue;
        };
        let name = percent_encoding::percent_decode_str(&section[offset + marker.len()..])
            .decode_utf8_lossy();
        if name == "Default Settings" {
            continue;
        }
        if reg_string(value(&map, "\"protocol\"")) != "ssh"
            && !value(&map, "\"protocol\"").is_empty()
        {
            report.skipped += 1;
            continue;
        }
        let mut s = session(
            &name,
            &reg_string(value(&map, "\"hostname\"")),
            &reg_string(value(&map, "\"username\"")),
        );
        let raw = value(&map, "\"portnumber\"");
        s.port = match raw
            .strip_prefix("dword:")
            .map(|hex| u16::from_str_radix(hex, 16).map_err(anyhow::Error::from))
            .unwrap_or_else(|| port(raw))
        {
            Ok(p) if p > 0 => p,
            _ => {
                report.skipped += 1;
                continue;
            }
        };
        s.private_key = reg_string(value(&map, "\"publickeyfile\""));
        s.use_agent = value(&map, "\"tryagent\"") != "dword:00000000";
        report.add(
            s,
            vec![t!("Check private key format and configure proxies manually.").into()],
        );
    }
    Ok(())
}

fn parse_moba(doc: &Document, report: &mut Report) -> Result<()> {
    for (section, map) in ini_case(&doc.text, false) {
        if !section.is_empty() && !section.to_ascii_lowercase().starts_with("bookmarks") {
            continue;
        }
        let subrep = map
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("subrep"))
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        for (name, raw) in &map {
            if name.eq_ignore_ascii_case("subrep") || name.eq_ignore_ascii_case("imgnum") {
                continue;
            }
            let Some(data) = raw.split('#').nth(2) else {
                continue;
            };
            let fields: Vec<_> = data.split('%').collect();
            if fields.first() != Some(&"0") {
                report.skipped += 1;
                continue;
            }
            if fields.len() < 4 {
                report.skipped += 1;
                continue;
            }
            let mut s = session(
                name,
                fields[1],
                if fields[3] == "<default>" {
                    ""
                } else {
                    fields[3]
                },
            );
            s.port = match port(fields[2]) {
                Ok(p) => p,
                Err(_) => {
                    report.skipped += 1;
                    continue;
                }
            };
            s.folder = subrep.into();
            report.add(s, vec![t!("Passwords, private keys, proxies and advanced settings must be configured manually.").into()]);
        }
    }
    Ok(())
}

fn json_string(object: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| match object.get(*key) {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

fn parse_windterm(doc: &Document, report: &mut Report) -> Result<()> {
    let data: Value =
        serde_json::from_str(&doc.text).map_err(|_| anyhow::anyhow!("Invalid JSON"))?;
    let list = data.as_array().context("Expected session array")?;
    for object in list {
        if !json_string(object, &["session.protocol"]).eq_ignore_ascii_case("ssh") {
            report.skipped += 1;
            continue;
        }
        let target = json_string(object, &["session.target"]);
        let (user, host) = target.rsplit_once('@').unwrap_or(("", &target));
        let mut s = session(&json_string(object, &["session.label"]), host, user);
        let explicit_user = json_string(object, &["ssh.user", "session.username"]);
        if !explicit_user.is_empty() {
            s.username = explicit_user;
        }
        s.port = match port(&json_string(object, &["session.port"])) {
            Ok(p) => p,
            Err(_) => {
                report.skipped += 1;
                continue;
            }
        };
        s.folder = json_string(object, &["session.group"]).replace('>', "/");
        s.private_key = json_string(object, &["ssh.identityFilePath"]);
        report.add(
            s,
            vec![
                t!("Encrypted auto-login credentials and proxies must be configured manually.")
                    .into(),
            ],
        );
    }
    Ok(())
}

// Tokenize the subset used by ssh_config without expanding variables or commands.
fn words(line: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && chars
                .peek()
                .is_some_and(|c| matches!(c, '"' | '\'' | ' ' | '#' | '\\'))
        {
            word.push(chars.next().unwrap());
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if quote.is_none() && c == '#' {
            break;
        } else if quote.is_none()
            && (c.is_whitespace()
                || (c == '=' && (result.is_empty() || result.len() == 1 && word.is_empty())))
        {
            if !word.is_empty() {
                result.push(std::mem::take(&mut word));
            }
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        result.push(word);
    }
    result
}

fn glob(pattern: &str, host: &str) -> bool {
    let p = pattern.to_ascii_lowercase().into_bytes();
    let h = host.to_ascii_lowercase().into_bytes();
    let (mut i, mut j, mut star, mut back) = (0, 0, None, 0);
    while j < h.len() {
        if i < p.len() && (p[i] == b'?' || p[i] == h[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == b'*' {
            star = Some(i);
            i += 1;
            back = j;
        } else if let Some(s) = star {
            back += 1;
            j = back;
            i = s + 1;
        } else {
            return false;
        }
    }
    while i < p.len() && p[i] == b'*' {
        i += 1;
    }
    i == p.len()
}

fn parse_openssh(doc: &Document, report: &mut Report) -> Result<()> {
    type HostBlock = (Vec<String>, Vec<(String, String)>);
    let mut blocks: Vec<HostBlock> = vec![(vec!["*".into()], vec![])];
    let mut aliases = Vec::new();
    for line in doc.text.lines() {
        let words = words(line);
        if words.len() < 2 {
            continue;
        }
        let key = words[0].to_ascii_lowercase();
        match key.as_str() {
            "host" => {
                let hosts = words[1..].to_vec();
                aliases.extend(
                    hosts
                        .iter()
                        .filter(|s| !s.contains(['*', '?', '!', '[', ']']))
                        .cloned(),
                );
                blocks.push((hosts, vec![]));
            }
            "match" => {
                blocks.push((vec![], vec![]));
                report
                    .warnings
                    .push(t!("OpenSSH Match blocks were skipped.").into());
            }
            "include" => report
                .warnings
                .push(t!("OpenSSH Include files were not read; import them separately.").into()),
            _ => blocks
                .last_mut()
                .unwrap()
                .1
                .push((key, words[1..].join(" "))),
        }
    }
    aliases.sort();
    aliases.dedup();
    for alias in aliases {
        let mut options = BTreeMap::new();
        for (patterns, settings) in &blocks {
            if patterns
                .iter()
                .any(|p| p.strip_prefix('!').is_some_and(|p| glob(p, &alias)))
            {
                continue;
            }
            if patterns
                .iter()
                .any(|p| !p.starts_with('!') && glob(p, &alias))
            {
                for (key, value) in settings {
                    options.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        let host = value(&options, "hostname")
            .replace("%h", &alias)
            .replace("%n", &alias);
        let mut s = session(
            &alias,
            if host.is_empty() { &alias } else { &host },
            value(&options, "user"),
        );
        if s.username.is_empty() {
            s.username = Session::new(Protocol::Ssh).username;
        }
        s.port = match port(value(&options, "port")) {
            Ok(p) => p,
            Err(_) => {
                report.skipped += 1;
                continue;
            }
        };
        s.private_key = value(&options, "identityfile").into();
        if let Some(home) = dirs::home_dir() {
            if let Some(rest) = s.private_key.strip_prefix("~/") {
                s.private_key = home.join(rest).to_string_lossy().into_owned();
            }
            s.private_key = s.private_key.replace("%d", &home.to_string_lossy());
        }
        s.private_key = s
            .private_key
            .replace("%h", &s.host)
            .replace("%r", &s.username)
            .replace("%n", &alias);
        if let Ok(n) = value(&options, "serveraliveinterval").parse() {
            s.keepalive = n;
        }
        s.use_agent = s.private_key.is_empty()
            && !value(&options, "identityagent").eq_ignore_ascii_case("none");
        let mut warnings = Vec::new();
        if options.keys().any(|k| {
            matches!(
                k.as_str(),
                "proxyjump"
                    | "proxycommand"
                    | "localforward"
                    | "remoteforward"
                    | "dynamicforward"
                    | "remotecommand"
                    | "localcommand"
                    | "identityagent"
            )
        }) {
            warnings.push(
                t!("Proxies, commands, forwards and custom agents must be configured manually.")
                    .into(),
            );
        }
        if s.host.contains('%') || s.private_key.contains('%') {
            warnings.push(t!("Unresolved OpenSSH tokens require manual editing.").into());
        }
        report.add(s, warnings);
    }
    Ok(())
}
