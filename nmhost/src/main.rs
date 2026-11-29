//! Chrome/Edge native messaging host for KDM: browser frames (4-byte length + JSON) <-> KDM's named pipe (JSON lines).
#![windows_subsystem = "windows"]

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::ClientOptions;

const MAX_FRAME: u32 = 8 << 20;

pub fn encode(json: &[u8]) -> Vec<u8> {
    let mut v = (json.len() as u32).to_le_bytes().to_vec();
    v.extend_from_slice(json);
    v
}

/// `Ok(None)` at a clean end of input.
pub fn read_frame(r: &mut impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(len);
    if n > MAX_FRAME {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut buf = vec![0u8; n as usize];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

/// Compact one browser message into a pipe line.
pub fn to_line(json: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    Some(format!("{v}\n"))
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())).unwrap_or_default()
}

/// `instance.txt` next to the host selects a test instance of KDM (same suffix as KDM_INSTANCE).
fn pipe_name() -> String {
    let inst = std::fs::read_to_string(exe_dir().join("instance.txt")).unwrap_or_default();
    format!(r"\\.\pipe\kermi-kdm{}", inst.trim())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let name = pipe_name();
    let mut pipe = None;
    for i in 0..60 {
        match ClientOptions::new().open(&name) {
            Ok(p) => {
                pipe = Some(p);
                break;
            }
            Err(_) => {
                if i == 0 && !exe_dir().join("instance.txt").exists() {
                    // KDM is not running: start it in the tray and wait for its pipe.
                    // (Never for a test instance: it would start a normal KDM on the real profile.)
                    let _ = std::process::Command::new(exe_dir().join("KDM.exe")).arg("--tray").spawn();
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }
    let Some(pipe) = pipe else { return };
    let (r, mut w) = tokio::io::split(pipe);

    // browser -> pipe (stdin is read on a plain thread: it blocks)
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        while let Ok(Some(f)) = read_frame(&mut stdin) {
            if let Some(l) = to_line(&f) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        }
    });
    let to_pipe = tokio::spawn(async move {
        while let Some(l) = rx.recv().await {
            if w.write_all(l.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    // pipe -> browser
    let mut lines = BufReader::new(r).lines();
    let mut out = std::io::stdout().lock();
    loop {
        tokio::select! {
            l = lines.next_line() => match l {
                Ok(Some(l)) => {
                    if out.write_all(&encode(l.trim().as_bytes())).and_then(|_| out.flush()).is_err() { break; }
                }
                _ => break,
            },
            _ = async { while !to_pipe.is_finished() { tokio::time::sleep(Duration::from_millis(200)).await; } } => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let f = encode(br#"{"t":"pong"}"#);
        assert_eq!(&f[..4], &12u32.to_le_bytes());
        let mut r = std::io::Cursor::new([f.clone(), f].concat());
        assert_eq!(read_frame(&mut r).unwrap().unwrap(), br#"{"t":"pong"}"#.to_vec());
        assert!(read_frame(&mut r).unwrap().is_some());
        assert!(read_frame(&mut r).unwrap().is_none());
    }

    #[test]
    fn oversized_frame_is_an_error() {
        let mut r = std::io::Cursor::new((64u32 << 20).to_le_bytes().to_vec());
        assert!(read_frame(&mut r).is_err());
    }

    #[test]
    fn browser_json_becomes_one_line() {
        assert_eq!(to_line(b"{\n \"t\": \"ping\"\n}").unwrap(), "{\"t\":\"ping\"}\n");
        assert!(to_line(b"not json").is_none());
    }
}
