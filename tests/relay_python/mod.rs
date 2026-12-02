//! Runs the server's helper, `src/via_relay.py`, with a Python found on this computer, as
//! `via_relay::COMMAND` does on the server.
//!
//! The helper asks for the OpenSSL library by the name it has on Linux. On Windows Python carries
//! it as `libcrypto-….dll`, which is found under that name only as a copy called `crypto.dll`.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// The path to look for Python on, for a test whose own `PATH` holds only fakes.
pub const PATH_ENV: &str = "PLAYR_TEST_PATH";

#[derive(Clone)]
pub struct Python {
    pub program: PathBuf,
    pub path: std::ffi::OsString,
}

fn search_path() -> std::ffi::OsString {
    std::env::var_os(PATH_ENV).or_else(|| std::env::var_os("PATH")).unwrap_or_default()
}

/// A Python that can run the helper; `dir` is for what it needs beside it. On Windows `None`,
/// with the reason printed, when there is none; elsewhere that is an error.
pub fn find(dir: &Path) -> Option<Python> {
    let path = search_path();
    if cfg!(not(windows)) {
        let found = std::env::split_paths(&path).map(|d| d.join("python3")).find(|p| p.is_file());
        return Some(Python { program: found.expect("python3 is needed to test the server's helper"), path });
    }
    for folder in std::env::split_paths(&path) {
        for name in ["python3.exe", "python.exe"] {
            let program = folder.join(name);
            // Those of the Microsoft Store only offer to install Python.
            if !program.is_file() || folder.ends_with("WindowsApps") {
                continue;
            }
            let Some(library) = crypto_library(&program) else { continue };
            let libs = dir.join("python libs");
            std::fs::create_dir_all(&libs).unwrap();
            std::fs::copy(library, libs.join("crypto.dll")).unwrap();
            let path = std::env::join_paths(std::iter::once(libs).chain(std::env::split_paths(&path))).unwrap();
            return Some(Python { program, path });
        }
    }
    eprintln!("skipped: no Python with an OpenSSL library (libcrypto-*.dll) on the path");
    None
}

fn crypto_library(python: &Path) -> Option<PathBuf> {
    let out = Command::new(python).args(["-c", "import sys; print(sys.base_prefix)"]).output().ok().filter(|o| o.status.success())?;
    let base = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    ["DLLs", "bin", "Library/bin"]
        .iter()
        .filter_map(|d| std::fs::read_dir(base.join(d)).ok())
        .flat_map(|files| files.flatten().map(|f| f.path()))
        .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("libcrypto") && n.ends_with(".dll")))
}

/// The end of the names that only the helper can reach, and then on this computer: a request
/// for one that arrives there went through the helper or a tunnel, never directly.
pub const SITE: &str = "site.test.invalid";

impl Python {
    /// [`helper`](Self::helper) that takes [`SITE`] for this computer; `dir` is for what that needs.
    pub fn helper_with_site(&self, config: &Path, dir: &Path) -> Command {
        let names = dir.join("python names");
        std::fs::create_dir_all(&names).unwrap();
        let program = format!(
            "import socket\nreal = socket.create_connection\ndef connect(address, *rest, **named):\n    host, port = address\n    \
             return real((\"127.0.0.1\" if host == \"{SITE}\" else host, port), *rest, **named)\nsocket.create_connection = connect\n"
        );
        std::fs::write(names.join("sitecustomize.py"), program).unwrap();
        let mut command = self.helper(config);
        command.env("PYTHONPATH", names);
        command
    }

    /// The helper's command, with `config` for the server's `~/.config`.
    pub fn helper(&self, config: &Path) -> Command {
        let program = playr::via_relay::COMMAND.strip_prefix("python3 -c '").and_then(|c| c.strip_suffix('\'')).expect("COMMAND is python3 -c '...'");
        let mut command = Command::new(&self.program);
        command.args(["-c", program]).env("PATH", &self.path).env("XDG_CONFIG_HOME", config);
        command
    }
}
