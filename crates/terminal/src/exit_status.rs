use std::fmt::{self, Display, Formatter};

/// Stands in for [`std::process::ExitStatus`], which can't hold an exit code in browsers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExitStatus {
    code: Option<i32>,
}

impl ExitStatus {
    pub(crate) fn from_code(code: Option<i32>) -> Self {
        Self { code }
    }

    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// The code is missing if a signal ended the process.
    pub fn code(&self) -> Option<i32> {
        self.code
    }
}

impl Display for ExitStatus {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self.code {
            Some(code) => write!(formatter, "exit status: {code}"),
            None => formatter.write_str("terminated by a signal"),
        }
    }
}
