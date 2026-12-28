// SPDX-License-Identifier: GPL-3.0-or-later
//! Commands from the CLI to the running daemon: one JSON line each way.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const MAX_LINE: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Request {
    Set { scene: String, output: Option<String> },
    Next { output: Option<String> },
    Prev { output: Option<String> },
    Pause,
    Resume,
    Toggle,
    Reload,
    Status,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    pub text: String,
}

/// One daemon per Sway session: the name comes from that session's socket.
pub fn socket_path(sway_socket: &Path) -> Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let session = sway_socket
        .file_stem()
        .context("SWAYSOCK is not a file")?
        .to_string_lossy()
        .into_owned();
    Ok(Path::new(&dir).join(format!("glyphbg-{session}.sock")))
}

pub fn listen(path: &Path) -> Result<UnixListener> {
    if UnixStream::connect(path).is_ok() {
        bail!("glyphbg is already running in this Sway session");
    }
    // Nobody answers, so anything there was left by a crash.
    let _ = std::fs::remove_file(path);
    UnixListener::bind(path).with_context(|| format!("creating {}", path.display()))
}

pub fn send(path: &Path, request: &Request) -> Result<Reply> {
    let mut s = UnixStream::connect(path).context("glyphbg is not running in this Sway session")?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    write_line(&mut s, request)?;
    read_line(&s)
}

pub fn write_line(w: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    w.write_all(&line)?;
    Ok(())
}

pub fn read_line<T: serde::de::DeserializeOwned>(r: impl Read) -> Result<T> {
    let mut line = String::new();
    BufReader::new(r.take(MAX_LINE * 16)).read_line(&mut line)?;
    serde_json::from_str(&line).context("malformed message")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        for r in [
            Request::Status,
            Request::Set {
                scene: "koi".into(),
                output: Some("DP-1".into()),
            },
        ] {
            let mut wire = Vec::new();
            write_line(&mut wire, &r).unwrap();
            assert_eq!(read_line::<Request>(wire.as_slice()).unwrap(), r);
        }
        assert!(read_line::<Request>(&b"rm -rf\n"[..]).is_err());
        assert!(read_line::<Request>(&b""[..]).is_err());
    }

    #[test]
    fn only_one_daemon_listens() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("s.sock");
        let first = listen(&path).unwrap();
        assert!(listen(&path).is_err());
        drop(first);
        assert!(listen(&path).is_ok(), "a stale socket is replaced");
    }
}
