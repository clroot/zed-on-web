//! Stands in for the `smol` crate in browsers, where it does not build.
//!
//! What only needs an executor is passed through. Processes, sockets and files can be named, but
//! using them fails with [`std::io::ErrorKind::Unsupported`].
//!
//! Crates depend on this for browsers only, and make it available under the usual name with
//! `extern crate web_smol as smol`.

pub use async_channel as channel;
pub use async_lock as lock;
pub use futures_lite::{future, io, pin, prelude, ready, stream};

fn unsupported(operation: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!("browsers cannot {operation}"),
    )
}

/// Runs the closure in place, because browsers have no threads to run it on.
pub async fn unblock<T>(operation: impl FnOnce() -> T) -> T {
    operation()
}

/// The reading or writing end of a resource that does not exist in browsers.
macro_rules! unavailable_stream {
    ($name:ident) => {
        #[derive(Debug)]
        pub struct $name(std::convert::Infallible);

        impl futures_lite::AsyncRead for $name {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buffer: &mut [u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                match self.0 {}
            }
        }

        impl futures_lite::AsyncWrite for $name {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buffer: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                match self.0 {}
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                match self.0 {}
            }

            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                match self.0 {}
            }
        }
    };
}

pub mod process {
    use super::unsupported;
    use std::{
        convert::Infallible,
        ffi::OsStr,
        future::{Future, ready},
        io,
        path::Path,
    };

    pub use std::process::{ExitStatus, Output, Stdio};

    #[derive(Debug)]
    pub struct Command(std::process::Command);

    impl From<std::process::Command> for Command {
        fn from(command: std::process::Command) -> Self {
            Self(command)
        }
    }

    impl Command {
        pub fn new(program: impl AsRef<OsStr>) -> Self {
            Self(std::process::Command::new(program))
        }

        pub fn arg(&mut self, argument: impl AsRef<OsStr>) -> &mut Self {
            self.0.arg(argument);
            self
        }

        pub fn args<I, S>(&mut self, arguments: I) -> &mut Self
        where
            I: IntoIterator<Item = S>,
            S: AsRef<OsStr>,
        {
            self.0.args(arguments);
            self
        }

        pub fn get_program(&self) -> &OsStr {
            self.0.get_program()
        }

        pub fn get_args(&self) -> impl Iterator<Item = &OsStr> {
            self.0.get_args()
        }

        pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
            self.0.env(key, value);
            self
        }

        pub fn envs<I, K, V>(&mut self, variables: I) -> &mut Self
        where
            I: IntoIterator<Item = (K, V)>,
            K: AsRef<OsStr>,
            V: AsRef<OsStr>,
        {
            self.0.envs(variables);
            self
        }

        pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
            self.0.env_remove(key);
            self
        }

        pub fn env_clear(&mut self) -> &mut Self {
            self.0.env_clear();
            self
        }

        pub fn current_dir(&mut self, directory: impl AsRef<Path>) -> &mut Self {
            self.0.current_dir(directory);
            self
        }

        pub fn stdin(&mut self, _stdio: impl Into<Stdio>) -> &mut Self {
            self
        }

        pub fn stdout(&mut self, _stdio: impl Into<Stdio>) -> &mut Self {
            self
        }

        pub fn stderr(&mut self, _stdio: impl Into<Stdio>) -> &mut Self {
            self
        }

        pub fn kill_on_drop(&mut self, _kill_on_drop: bool) -> &mut Self {
            self
        }

        pub fn spawn(&mut self) -> io::Result<Child> {
            Err(unsupported("start processes"))
        }

        pub fn output(&mut self) -> impl Future<Output = io::Result<Output>> + use<> {
            ready(Err(unsupported("start processes")))
        }

        pub fn status(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + use<> {
            ready(Err(unsupported("start processes")))
        }
    }

    #[derive(Debug)]
    pub struct Child {
        pub stdin: Option<ChildStdin>,
        pub stdout: Option<ChildStdout>,
        pub stderr: Option<ChildStderr>,
        never: Infallible,
    }

    impl Child {
        pub fn id(&self) -> u32 {
            match self.never {}
        }

        pub fn kill(&mut self) -> io::Result<()> {
            match self.never {}
        }

        pub fn try_status(&mut self) -> io::Result<Option<ExitStatus>> {
            match self.never {}
        }

        pub async fn status(&mut self) -> io::Result<ExitStatus> {
            match self.never {}
        }

        pub async fn output(self) -> io::Result<Output> {
            match self.never {}
        }
    }

    unavailable_stream!(ChildStdin);
    unavailable_stream!(ChildStdout);
    unavailable_stream!(ChildStderr);
}

pub mod net {
    use super::unsupported;
    use std::{convert::Infallible, io, net::SocketAddr};

    #[derive(Debug)]
    pub struct TcpListener(Infallible);

    impl TcpListener {
        pub async fn bind<A>(_address: A) -> io::Result<Self> {
            Err(unsupported("listen for connections"))
        }

        pub fn local_addr(&self) -> io::Result<SocketAddr> {
            match self.0 {}
        }
    }

    unavailable_stream!(TcpStream);

    impl TcpStream {
        pub async fn connect<A>(_address: A) -> io::Result<Self> {
            Err(unsupported("open TCP connections"))
        }
    }
}

/// Zed's own `Fs` has an in-memory implementation for browsers. This is for the code that
/// bypasses it.
pub mod fs {
    use super::unsupported;
    use futures_lite::{AsyncSeek, stream};
    use std::{
        convert::Infallible,
        ffi::OsString,
        io,
        path::{Path, PathBuf},
        pin::Pin,
        task::{Context, Poll},
    };

    pub use std::fs::Metadata;

    fn unsupported_access(path: impl AsRef<Path>) -> io::Error {
        unsupported(&format!("access {:?}", path.as_ref()))
    }

    macro_rules! unsupported_operations {
        ($($name:ident -> $output:ty),+ $(,)?) => {
            $(
                pub async fn $name(path: impl AsRef<Path>) -> io::Result<$output> {
                    Err(unsupported_access(path))
                }
            )+
        };
    }

    unsupported_operations! {
        create_dir -> (),
        create_dir_all -> (),
        metadata -> Metadata,
        read_dir -> ReadDir,
        read_to_string -> String,
        remove_dir_all -> (),
        symlink_metadata -> Metadata,
    }

    pub async fn write(path: impl AsRef<Path>, _contents: impl AsRef<[u8]>) -> io::Result<()> {
        Err(unsupported_access(path))
    }

    pub async fn rename(source: impl AsRef<Path>, _target: impl AsRef<Path>) -> io::Result<()> {
        Err(unsupported_access(source))
    }

    pub type ReadDir = stream::Empty<io::Result<DirEntry>>;

    #[derive(Debug)]
    pub struct DirEntry(Infallible);

    impl DirEntry {
        pub fn path(&self) -> PathBuf {
            match self.0 {}
        }

        pub fn file_name(&self) -> OsString {
            match self.0 {}
        }
    }

    unavailable_stream!(File);

    impl File {
        pub async fn open(path: impl AsRef<Path>) -> io::Result<Self> {
            Err(unsupported_access(path))
        }

        pub async fn create(path: impl AsRef<Path>) -> io::Result<Self> {
            Err(unsupported_access(path))
        }
    }

    impl From<std::fs::File> for File {
        fn from(_file: std::fs::File) -> Self {
            unreachable!("browsers have no files to open")
        }
    }

    impl AsyncSeek for File {
        fn poll_seek(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _position: io::SeekFrom,
        ) -> Poll<io::Result<u64>> {
            match self.0 {}
        }
    }
}
