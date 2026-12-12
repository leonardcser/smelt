//! Project-local datagrams. Addresses name live endpoints, not processes or sessions.
use crate::runtime_dir::{create_private_dir, runtime_root, uid};
use sha2::{Digest, Sha256};
use std::os::unix::net::UnixDatagram;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const LIMIT: usize = 8192;

pub struct Endpoint {
    socket: UnixDatagram,
    reader: tokio::net::UnixDatagram,
    dir: tempfile::TempDir,
    root: PathBuf,
}

impl Endpoint {
    /// Resolve the repository and bind within a Tokio blocking worker.
    pub fn open(cwd: &Path, namespace: &str) -> io::Result<Self> {
        if namespace.is_empty() {
            return Err(io::Error::other("empty IPC namespace"));
        }
        let project = smelt_worktree::git_common_dir(cwd)
            .unwrap_or_else(|| cwd.canonicalize().unwrap_or_else(|_| cwd.into()));
        let name = format!("smelt-ipc-{}", uid());
        let mut base = runtime_root().join(&name);
        // sockaddr_un has 104 bytes on macOS, including the trailing NUL.
        if base.as_os_str().len() + 1 + 32 + 1 + 20 + 7 >= 104 {
            base = PathBuf::from("/tmp").join(name);
        }
        create_private_dir(&base)?;
        let hash = Sha256::new()
            .chain_update(project.as_os_str().as_encoded_bytes())
            .chain_update([0])
            .chain_update(namespace)
            .finalize();
        let root = base.join(smelt_text::hex_lower(&hash[..16]));
        create_private_dir(&root)?;
        let dir = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(20)
            .tempdir_in(&root)?;
        let socket = UnixDatagram::bind(dir.path().join("socket"))?;
        socket.set_nonblocking(true)?;
        let reader = tokio::net::UnixDatagram::from_std(socket.try_clone()?)?;
        Ok(Self {
            socket,
            reader,
            dir,
            root,
        })
    }

    pub fn id(&self) -> &str {
        self.dir.path().file_name().unwrap().to_str().unwrap()
    }

    pub fn publish(&self, metadata: &[u8]) -> io::Result<()> {
        if metadata.len() > LIMIT {
            return Err(io::Error::other("IPC metadata exceeds 8 KiB"));
        }
        let tmp = self.dir.path().join("new");
        fs::write(&tmp, metadata)?;
        fs::rename(tmp, self.dir.path().join("metadata"))
    }

    fn peer(&self, id: &str) -> io::Result<PathBuf> {
        if id.len() != 20 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) || id == self.id() {
            return Err(io::Error::other("invalid IPC destination"));
        }
        Ok(self.root.join(id))
    }

    pub fn list(&self) -> io::Result<Vec<(String, Vec<u8>)>> {
        let mut peers = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let id = entry?.file_name().to_string_lossy().into_owned();
            let Ok(path) = self.peer(&id) else { continue };
            let Ok(metadata) = fs::read(path.join("metadata")) else {
                continue;
            };
            match UnixDatagram::unbound()?.connect(path.join("socket")) {
                Ok(()) => peers.push((id, metadata)),
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    // Published addresses are never rebound, even after a crash.
                    let _ = fs::remove_dir_all(path);
                }
                Err(_) => (),
            }
        }
        peers.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(peers)
    }

    pub fn send(&self, id: &str, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > LIMIT {
            return Err(io::Error::other("IPC payload exceeds 8 KiB"));
        }
        self.socket.send_to(bytes, self.peer(id)?.join("socket"))?;
        Ok(())
    }

    pub async fn receive(&self) -> io::Result<(String, Vec<u8>)> {
        let mut buf = vec![0; LIMIT + 1];
        loop {
            let (n, addr) = self.reader.recv_from(&mut buf).await?;
            let Some(path) = addr.as_pathname() else {
                continue;
            };
            let Some(id) = path
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
            else {
                continue;
            };
            if n <= LIMIT && self.peer(id).is_ok_and(|dir| dir.join("socket") == path) {
                buf.truncate(n);
                return Ok((id.to_owned(), buf));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn endpoints_isolate_projects_and_namespaces_and_reject_stale_addresses() {
        let project = tempfile::tempdir().unwrap();
        let a = Endpoint::open(project.path(), "one").unwrap();
        let b = Endpoint::open(project.path(), "one").unwrap();
        let c = Endpoint::open(project.path(), "two").unwrap();
        let d = Endpoint::open(&project.path().join("other"), "one").unwrap();
        let id = b.id().to_owned();
        b.publish(b"first").unwrap();
        b.publish(b"second").unwrap();
        assert_eq!(a.list().unwrap(), [(id.clone(), b"second".to_vec())]);
        for other in [&c, &d] {
            assert!(other.list().unwrap().is_empty());
            assert!(other.send(&id, b"wrong scope").is_err());
        }
        assert!(a.send("../invalid", b"").is_err());
        assert!(a.send(&id, &[0; LIMIT + 1]).is_err());
        a.send(&id, b"hello").unwrap();
        assert_eq!(
            b.receive().await.unwrap(),
            (a.id().to_owned(), b"hello".to_vec())
        );
        drop(b);
        assert!(a.list().unwrap().is_empty());
        assert!(a.send(&id, b"stale").is_err());
    }
}
