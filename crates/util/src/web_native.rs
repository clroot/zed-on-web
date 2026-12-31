//! Stands in for the modules that need an operating system, which browsers lack.
//!
//! Commands can be described, because their descriptions are sent to remote hosts, but starting
//! them and accessing the file system fails.

use std::io;

fn unsupported(operation: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("browsers cannot {operation}"),
    )
}

pub mod archive {
    use super::unsupported;
    use anyhow::Result;
    use futures::{AsyncRead, AsyncSeek};
    use std::path::Path;

    pub async fn extract_zip<R: AsyncRead + Unpin>(_destination: &Path, _reader: R) -> Result<()> {
        Err(unsupported("extract archives").into())
    }

    pub async fn extract_seekable_zip<R: AsyncRead + AsyncSeek + Unpin>(
        _destination: &Path,
        _reader: R,
    ) -> Result<()> {
        Err(unsupported("extract archives").into())
    }
}

pub mod fs {
    use super::unsupported;
    use std::{
        io,
        path::{Path, PathBuf},
    };

    pub async fn remove_matching<F>(_directory: &Path, _predicate: F)
    where
        F: Fn(&Path) -> bool,
    {
    }

    pub async fn find_file_name_in_dir<F>(_directory: &Path, _predicate: F) -> Option<PathBuf>
    where
        F: Fn(&str) -> bool,
    {
        None
    }

    pub async fn make_file_executable(_path: &Path) -> io::Result<()> {
        Err(unsupported("change file permissions"))
    }
}

pub mod shell_env {
    use super::unsupported;
    use anyhow::Result;
    use collections::HashMap;
    use std::path::Path;

    pub async fn capture(
        _shell_path: impl AsRef<Path>,
        _arguments: &[String],
        _directory: impl AsRef<Path>,
    ) -> Result<HashMap<String, String>> {
        Err(unsupported("start a shell").into())
    }
}

pub mod process {
    use super::unsupported;
    use anyhow::Result;
    use std::{
        ops::{Deref, DerefMut},
        process::{Output, Stdio},
    };

    pub struct Child(smol::process::Child);

    impl Deref for Child {
        type Target = smol::process::Child;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl DerefMut for Child {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }

    impl Child {
        pub fn spawn(
            _command: std::process::Command,
            _stdin: Stdio,
            _stdout: Stdio,
            _stderr: Stdio,
        ) -> Result<Self> {
            Err(unsupported("start processes").into())
        }

        pub async fn output(self) -> Result<Output> {
            Ok(self.0.output().await?)
        }

        pub fn kill(&mut self) -> Result<()> {
            Ok(self.0.kill()?)
        }
    }
}
