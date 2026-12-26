//! How processes of one user on this machine reach each other: over a Unix
//! socket that only the user can open, or a named pipe on Windows.
#[cfg(unix)]
pub(crate) use unix::{address, connect, Stream};
#[cfg(unix)]
pub use unix::{bind, Accepted, Acceptor, Address};
#[cfg(windows)]
pub(crate) use windows::{address, connect, Stream};
#[cfg(windows)]
pub use windows::{bind, Accepted, Acceptor, Address};

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use tokio::net::UnixListener;
    pub(crate) use tokio::net::UnixStream as Stream;

    pub type Accepted = Stream;
    pub struct Acceptor(UnixListener);

    /// Where this process listens, until it is dropped.
    pub struct Address(PathBuf);

    pub fn bind() -> io::Result<(Address, Acceptor)> {
        let path = address(std::process::id())?;
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok((Address(path), Acceptor(listener)))
    }

    impl Drop for Address {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    impl Acceptor {
        /// Cancel safe.
        pub async fn accept(&mut self) -> io::Result<Accepted> {
            self.0.accept().await.map(|(stream, _)| stream)
        }
    }

    /// Reaches whoever listens at `address`.
    pub(crate) async fn connect(address: &Path) -> io::Result<Stream> {
        Stream::connect(address).await
    }

    /// Where the process `pid` listens.
    pub(crate) fn address(pid: u32) -> io::Result<PathBuf> {
        let directory = crate::public_status::control_dir()?;
        Ok(directory.join(format!("{pid}.sock")))
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    pub(crate) use tokio::net::windows::named_pipe::NamedPipeClient as Stream;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

    pub type Accepted = NamedPipeServer;

    /// What `connect` gets while the acceptor makes room for the next client.
    const ERROR_PIPE_BUSY: i32 = 231;

    pub struct Acceptor {
        name: PathBuf,
        /// The end of the pipe that the next client gets.
        free: NamedPipeServer,
    }

    /// The pipe goes away with the acceptor.
    pub struct Address;

    /// By default, Windows lets only the user and administrators write to the
    /// pipe, and tokio refuses clients on other machines.
    pub fn bind() -> io::Result<(Address, Acceptor)> {
        let name = address(std::process::id())?;
        // Fails if someone else listens under this name.
        let free = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)?;
        Ok((Address, Acceptor { name, free }))
    }

    impl Acceptor {
        /// Cancel safe.
        pub async fn accept(&mut self) -> io::Result<Accepted> {
            self.free.connect().await?;
            let next = ServerOptions::new().create(&self.name)?;
            Ok(std::mem::replace(&mut self.free, next))
        }
    }

    /// Reaches whoever listens at `address`.
    pub(crate) async fn connect(address: &Path) -> io::Result<Stream> {
        loop {
            match ClientOptions::new().open(address) {
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                opened => return opened,
            }
        }
    }

    /// Where the process `pid` listens.
    pub(crate) fn address(pid: u32) -> io::Result<PathBuf> {
        Ok(format!(r"\\.\pipe\smelt-live-{pid}").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn every_client_reaches_the_process_that_listens() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let directory = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", directory.path());
        let own = address(std::process::id()).unwrap();
        assert!(connect(&own).await.is_err());

        let (bound, mut acceptor) = bind().unwrap();
        let answers = tokio::spawn(async move {
            for _ in 0..8 {
                let mut client = acceptor.accept().await.unwrap();
                tokio::spawn(async move {
                    let asked = client.read_u8().await.unwrap();
                    client.write_u8(asked + 100).await.unwrap();
                });
            }
        });
        let mut clients = tokio::task::JoinSet::new();
        for id in 0..8 {
            let own = own.clone();
            clients.spawn(async move {
                let mut stream = connect(&own).await.unwrap();
                stream.write_u8(id).await.unwrap();
                assert_eq!(stream.read_u8().await.unwrap(), id + 100);
            });
        }
        clients.join_all().await;
        answers.await.unwrap();
        drop(bound);
        assert!(connect(&own).await.is_err());
    }
}
