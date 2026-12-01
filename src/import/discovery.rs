//! Bounded discovery of known configuration locations. Discovery checks paths,
//! and reads vendor configuration pointers on Windows; it does not load secrets.
use std::path::{Path, PathBuf};

use super::{Report, Source};
use anyhow::Result;

#[cfg(windows)]
mod registry;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    Path(PathBuf),
    #[cfg(windows)]
    PuttyRegistry,
}

impl Location {
    pub fn label(&self) -> String {
        match self {
            Self::Path(path) => path.display().to_string(),
            #[cfg(windows)]
            Self::PuttyRegistry => r"HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions".into(),
        }
    }
}

/// Read only locations selected in the preview, through the same import parsers.
pub fn load_locations(source: Source, locations: &[Location]) -> Result<Report> {
    let paths: Vec<_> = locations
        .iter()
        .filter_map(|location| match location {
            Location::Path(path) => Some(path.clone()),
            #[cfg(windows)]
            Location::PuttyRegistry => None,
        })
        .collect();
    let report = super::load(source, &paths)?;
    #[cfg(windows)]
    let report = {
        let mut report = report;
        if locations.contains(&Location::PuttyRegistry) {
            anyhow::ensure!(source == Source::Putty, "Invalid registry import source");
            let document = super::Document {
                path: "PuTTY.reg".into(),
                text: registry::putty_export()?,
            };
            super::parse_putty(&document, &mut report)?;
        }
        report
    };
    Ok(report)
}

#[derive(Default)]
struct Roots {
    home: Option<PathBuf>,
    documents: Option<PathBuf>,
    config: Option<PathBuf>,
    local: Option<PathBuf>,
    roaming: Option<PathBuf>,
    installations: Vec<PathBuf>,
}

impl Roots {
    fn current() -> Self {
        let home = dirs::home_dir();
        let mut installations = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                installations.push(parent.to_path_buf());
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            installations.push(cwd);
        }
        for name in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(path) = std::env::var_os(name) {
                installations.push(path.into());
            }
        }
        if let Some(local) = dirs::data_local_dir() {
            installations.push(local.join("Programs"));
        }
        for cloud in ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"] {
            if let Some(path) = std::env::var_os(cloud) {
                installations.push(PathBuf::from(path).join("Documents"));
            }
        }
        for path in [
            dirs::desktop_dir(),
            dirs::download_dir(),
            home.as_ref().map(|p| p.join("Applications")),
        ]
        .into_iter()
        .flatten()
        {
            installations.push(path);
        }
        #[cfg(unix)]
        installations.extend(
            ["/Applications", "/opt", "/usr/local/share", "/usr/share"]
                .into_iter()
                .map(PathBuf::from),
        );
        Self {
            home,
            documents: dirs::document_dir(),
            config: dirs::config_dir(),
            local: dirs::data_local_dir(),
            roaming: dirs::data_dir(),
            installations,
        }
    }
}

/// Search common locations and, optionally, up to six levels in a user-selected
/// directory. Never walk an entire drive implicitly or follow directory links.
pub fn discover(source: Source, search_root: Option<&Path>) -> Vec<Location> {
    let paths = discover_with(source, &Roots::current(), search_root);
    #[cfg(windows)]
    let paths = {
        let mut paths = paths;
        if source == Source::SecureCrt {
            for key in [
                r"Software\VanDyke\SecureCRT",
                r"Software\Van Dyke Technologies\SecureCRT 3.0\Global",
            ] {
                if let Some(path) = registry::string(key, "Config Path") {
                    add_existing(&mut paths, Path::new(&path).join("Sessions"));
                }
            }
        }
        if source == Source::Putty && registry::has_putty_sessions() {
            paths.push(Location::PuttyRegistry);
        }
        paths
    };
    paths
}

fn discover_with(source: Source, roots: &Roots, search_root: Option<&Path>) -> Vec<Location> {
    let mut result = Vec::new();
    let mut base_paths = Vec::new();
    for root in [
        &roots.home,
        &roots.documents,
        &roots.config,
        &roots.local,
        &roots.roaming,
    ]
    .into_iter()
    .flatten()
    {
        base_paths.push(root.clone());
    }
    if let Some(home) = &roots.home {
        base_paths.extend([
            home.join("Documents"),
            home.join("Library/Application Support"),
        ]);
    }
    for base in &base_paths {
        probe(source, base, &mut result);
    }
    let prefix = source.label().to_ascii_lowercase();
    for root in &roots.installations {
        probe(source, root, &mut result);
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.take(1024).flatten() {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                let matches =
                    name.starts_with(&prefix) || (source == Source::MobaXterm && name == "mobatek");
                if matches && is_directory(&entry.path()) {
                    probe(source, &entry.path(), &mut result);
                }
            }
        }
    }
    if let Some(root) = search_root {
        let mut stack = vec![(root.to_path_buf(), 0)];
        let mut budget = 5000;
        while let Some((dir, depth)) = stack.pop() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            if !is_directory(&dir) {
                continue;
            }
            probe(source, &dir, &mut result);
            if depth >= 6 {
                continue;
            }
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.take(budget.min(1024)).flatten() {
                    budget = budget.saturating_sub(1);
                    if is_directory(&entry.path()) {
                        stack.push((entry.path(), depth + 1));
                    }
                }
            }
        }
    }
    result
}

fn probe(source: Source, base: &Path, result: &mut Vec<Location>) {
    let suffixes: &[&str] = match source {
        Source::FinalShell => &[
            "conn",
            "finalshell/conn",
            "FinalShell/conn",
            ".finalshell/conn",
            "Library/FinalShell/conn",
        ],
        Source::OpenSsh => &[".ssh/config"],
        Source::Xshell => &[
            "Xshell/Sessions",
            "NetSarang/Xshell/Sessions",
            "NetSarang Computer/8/Xshell/Sessions",
            "NetSarang Computer/7/Xshell/Sessions",
            "NetSarang Computer/6/Xshell/Sessions",
            "NetSarang Computer/5/Xshell/Sessions",
        ],
        Source::Putty => &[
            "putty.reg",
            "PuTTY.reg",
            "putty-sessions.reg",
            "PuTTY/sessions.reg",
        ],
        Source::MobaXterm => &["MobaXterm.ini", "MobaXterm/MobaXterm.ini"],
        Source::WindTerm => &[
            "user.sessions",
            "terminal/user.sessions",
            "profiles/default.v10/terminal/user.sessions",
            ".wind/profiles/default.v10/terminal/user.sessions",
        ],
        Source::SecureCrt => &[
            "VanDyke/Config/Sessions",
            "VanDyke/SecureCRT/Config/Sessions",
            ".vandyke/SecureCRT/Config/Sessions",
            "Config/Sessions",
        ],
    };
    for suffix in suffixes {
        add_existing(result, base.join(suffix));
    }
    let name = base.file_name().unwrap_or_default().to_string_lossy();
    if source == Source::Xshell {
        if name.to_ascii_lowercase().starts_with("xshell") {
            add_existing(result, base.join("Sessions"));
        }
        if let Ok(entries) = std::fs::read_dir(base.join("NetSarang Computer")) {
            for entry in entries.take(64).flatten() {
                if is_directory(&entry.path()) {
                    add_existing(result, entry.path().join("Xshell/Sessions"));
                }
            }
        }
    }
    let sessions_directory = name.eq_ignore_ascii_case("Sessions")
        && match source {
            Source::Xshell => contains_session_file(base, "xsh"),
            Source::SecureCrt => contains_session_file(base, "ini"),
            _ => false,
        };
    if (source == Source::FinalShell && name.eq_ignore_ascii_case("conn")) || sessions_directory {
        add_existing(result, base.to_path_buf());
    }
    if source == Source::WindTerm {
        // Profile names may vary between WindTerm versions or installations.
        for profiles in [base.join("profiles"), base.join(".wind/profiles")] {
            if let Ok(entries) = std::fs::read_dir(profiles) {
                for entry in entries.take(128).flatten() {
                    if is_directory(&entry.path()) {
                        add_existing(result, entry.path().join("terminal/user.sessions"));
                    }
                }
            }
        }
    }
}

fn is_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

// When a custom search encounters a generic "Sessions" directory, distinguish
// Xshell from SecureCRT by the files, including nested session groups.
fn contains_session_file(root: &Path, extension: &str) -> bool {
    let mut pending = vec![(root.to_path_buf(), 0)];
    let mut remaining = 1024usize;
    while let Some((path, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(path) else {
            continue;
        };
        for entry in entries.take(remaining).flatten() {
            if remaining == 0 {
                return false;
            }
            remaining -= 1;
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if kind.is_file()
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(extension))
            {
                return true;
            }
            if kind.is_dir() && depth < 6 {
                pending.push((path, depth + 1));
            }
        }
        if remaining == 0 {
            break;
        }
    }
    false
}

fn add_existing(result: &mut Vec<Location>, path: PathBuf) {
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return;
    };
    if meta.file_type().is_symlink() || (!meta.is_dir() && !meta.is_file()) {
        return;
    }
    let Ok(canonical) = path.canonicalize() else {
        return;
    };
    let duplicate = result.iter().any(|location| match location {
        Location::Path(p) => p.canonicalize().ok().as_ref() == Some(&canonical),
        #[cfg(windows)]
        Location::PuttyRegistry => false,
    });
    if !duplicate {
        result.push(Location::Path(path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}").unwrap();
    }

    #[test]
    fn finds_each_tools_common_location_and_deduplicates() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        for relative in [
            "finalshell/conn/host.json",
            ".ssh/config",
            "NetSarang Computer/7/Xshell/Sessions/host.xsh",
            "putty.reg",
            "MobaXterm/MobaXterm.ini",
            ".wind/profiles/default.v12/terminal/user.sessions",
            "VanDyke/Config/Sessions/host.ini",
        ] {
            file(&base.join(relative));
        }
        let roots = Roots {
            home: Some(base.into()),
            local: Some(base.into()),
            documents: Some(base.into()),
            ..Default::default()
        };
        for source in Source::ALL {
            let found = discover_with(source, &roots, None);
            assert_eq!(found.len(), 1, "{}: {found:?}", source.label());
        }
    }

    #[test]
    fn finds_versioned_portable_installations_and_extra_search_root() {
        let dir = tempfile::tempdir().unwrap();
        file(
            &dir.path()
                .join("WindTerm_2.7.0/profiles/default.v10/terminal/user.sessions"),
        );
        let roots = Roots {
            installations: vec![dir.path().into()],
            ..Default::default()
        };
        assert_eq!(discover_with(Source::WindTerm, &roots, None).len(), 1);
        file(&dir.path().join("Xshell_Portable/Sessions/host.xsh"));
        assert_eq!(discover_with(Source::Xshell, &roots, None).len(), 1);
        assert!(discover_with(Source::SecureCrt, &Roots::default(), Some(dir.path())).is_empty());
        file(&dir.path().join("Tools/SSH/finalshell/conn/host.json"));
        assert_eq!(
            discover_with(Source::FinalShell, &Roots::default(), Some(dir.path())).len(),
            1
        );
        assert!(discover_with(Source::OpenSsh, &Roots::default(), Some(dir.path())).is_empty());
    }

    #[test]
    fn selected_locations_use_existing_parsers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conn");
        file(&path.join("a.json"));
        std::fs::write(
            path.join("a.json"),
            r#"{"host":"server","user_name":"root"}"#,
        )
        .unwrap();
        let r = load_locations(Source::FinalShell, &[Location::Path(path)]).unwrap();
        assert_eq!(r.candidates.len(), 1);
        assert_eq!(r.candidates[0].session.host, "server");
    }
}
