//! One window per user on Linux and Windows, where starting the app again
//! starts a second process. The second process hands its folders to the first
//! one and exits. macOS does this itself (see `application:openURLs:` in
//! `main.rs`).
//!
//! The first process listens on a loopback port and writes the port and a
//! random token to [`INSTANCE_FILE`] in the wtm config directory. A file left
//! behind by a crash is harmless: nothing answers, so the next launch becomes
//! the first process and replaces it.
//!
//! Two launches at the same moment can both find nobody listening. The one
//! that wrote the file last is the one later launches reach, so the other one
//! hands over to it before showing a window (see [`replaced`]).

use std::hash::{BuildHasher, RandomState};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const INSTANCE_FILE: &str = "gui-instance.json";
const TIMEOUT: Duration = Duration::from_secs(2);
/// Windows retries a refused loopback connection for two seconds, which would
/// delay the first launch after a crash.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const ACCEPTED: &str = "ok\n";

#[derive(Serialize, Deserialize)]
struct Instance {
    port: u16,
    token: String,
}

#[derive(Serialize, Deserialize)]
struct Request {
    token: String,
    folders: Vec<PathBuf>,
}

/// Ask the app that is already running to open `folders` and come to the
/// front. Returns false when no running app answered.
pub fn hand_over(config_dir: &Path, folders: &[PathBuf]) -> bool {
    try_hand_over(config_dir, folders).unwrap_or(false)
}

fn try_hand_over(config_dir: &Path, folders: &[PathBuf]) -> io::Result<bool> {
    let raw = std::fs::read(config_dir.join(INSTANCE_FILE))?;
    let instance: Instance = serde_json::from_slice(&raw)?;
    let mut request = serde_json::to_vec(&Request {
        token: instance.token,
        folders: folders.to_vec(),
    })?;
    request.push(b'\n');

    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, instance.port));
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(&request)?;
    let mut answer = String::new();
    BufReader::new(stream.take(ACCEPTED.len() as u64)).read_line(&mut answer)?;
    Ok(answer == ACCEPTED)
}

/// Become the running app: call `on_request` with the folders of every later
/// launch. `on_request` runs on a background thread. Returns the token that
/// [`stop`] needs.
pub fn listen(
    config_dir: &Path,
    on_request: impl Fn(Vec<PathBuf>) + Send + 'static,
) -> io::Result<String> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let token = random_token();
    write_private(
        config_dir,
        &serde_json::to_vec(&Instance {
            port: listener.local_addr()?.port(),
            token: token.clone(),
        })?,
    )?;
    let own_token = token.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if let Ok(folders) = accept(stream, &token) {
                on_request(folders);
            }
        }
    });
    Ok(own_token)
}

/// Stop announcing this process, so the next launch does not try to reach it.
/// A file that another process has written since then stays.
pub fn stop(config_dir: &Path, token: &str) {
    if announced_token(config_dir).is_some_and(|announced| announced == token) {
        let _ = std::fs::remove_file(config_dir.join(INSTANCE_FILE));
    }
}

/// Whether another process has announced itself since [`listen`] returned
/// `token`.
pub fn replaced(config_dir: &Path, token: &str) -> bool {
    announced_token(config_dir).is_some_and(|announced| announced != token)
}

fn announced_token(config_dir: &Path) -> Option<String> {
    let raw = std::fs::read(config_dir.join(INSTANCE_FILE)).ok()?;
    let instance: Instance = serde_json::from_slice(&raw).ok()?;
    Some(instance.token)
}

fn accept(mut stream: TcpStream, token: &str) -> io::Result<Vec<PathBuf>> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&stream).take(MAX_REQUEST_BYTES)).read_line(&mut line)?;
    let request: Request = serde_json::from_str(&line)?;
    if request.token != token {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.write_all(ACCEPTED.as_bytes())?;
    Ok(request.folders)
}

/// `RandomState` is seeded by the operating system, which is random enough to
/// keep other local users from sending folders to this window.
fn random_token() -> String {
    format!(
        "{:016x}{:016x}",
        RandomState::new().hash_one(0),
        RandomState::new().hash_one(1)
    )
}

fn write_private(config_dir: &Path, contents: &[u8]) -> io::Result<()> {
    std::fs::create_dir_all(config_dir)?;
    let new = config_dir.join(format!("{INSTANCE_FILE}.{}", std::process::id()));
    let _ = std::fs::remove_file(&new);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&new)?.write_all(contents)?;
    std::fs::rename(new, config_dir.join(INSTANCE_FILE))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn a_second_launch_hands_its_folders_to_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        assert!(!hand_over(dir.path(), &[]), "nothing is running yet");

        let token = listen(dir.path(), move |folders| tx.send(folders).unwrap()).unwrap();

        let folder = PathBuf::from("/projects/with space/ünïcode");
        assert!(hand_over(dir.path(), std::slice::from_ref(&folder)));
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), vec![folder]);
        assert!(hand_over(dir.path(), &[]), "a launch without a folder");
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), Vec::<PathBuf>::new());

        stop(dir.path(), "another process");
        assert!(
            hand_over(dir.path(), &[]),
            "only the owner removes the file"
        );
        stop(dir.path(), &token);
        assert!(!hand_over(dir.path(), &[]), "a quit app takes nothing");
    }

    #[test]
    fn a_file_left_by_a_crash_does_not_stop_the_next_launch() {
        let dir = tempfile::tempdir().unwrap();
        let free_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let stale = Instance {
            port: free_port,
            token: "old".into(),
        };
        write_private(dir.path(), &serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(!hand_over(dir.path(), &[]));

        listen(dir.path(), |_| {}).unwrap();
        assert!(hand_over(dir.path(), &[]));
    }

    #[test]
    fn of_two_launches_at_the_same_moment_one_gives_way() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        // Both found nobody listening, so both listen.
        let first = listen(dir.path(), |_| {}).unwrap();
        assert!(!replaced(dir.path(), &first));
        let second = listen(dir.path(), move |folders| tx.send(folders).unwrap()).unwrap();

        assert!(replaced(dir.path(), &first));
        assert!(!replaced(dir.path(), &second));
        let folder = PathBuf::from("/projects/first");
        assert!(hand_over(dir.path(), std::slice::from_ref(&folder)));
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), vec![folder]);

        stop(dir.path(), &second);
        assert!(!replaced(dir.path(), &first), "nobody to give way to");
    }

    #[test]
    fn a_request_with_the_wrong_token_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        listen(dir.path(), move |folders| tx.send(folders).unwrap()).unwrap();
        let path = dir.path().join(INSTANCE_FILE);
        let mut instance: Instance =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        instance.token = "guess".into();
        std::fs::write(&path, serde_json::to_vec(&instance).unwrap()).unwrap();

        assert!(!hand_over(dir.path(), &[PathBuf::from("/x")]));
        assert!(rx.try_recv().is_err());
    }
}
