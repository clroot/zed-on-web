use std::{path::PathBuf, sync::Arc};

use gpui::Context;
use parking_lot::RwLock;
use web_transport::PtyClient;

use crate::Terminal;

/// The process IDs on the server have no meaning in the browser, so there never is one of these.
pub enum ProcessIdGetter {}

impl ProcessIdGetter {
    pub fn fallback_pid(&self) -> u32 {
        match *self {}
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProcessInfo {
    pub(crate) name: String,
    pub(crate) cwd: PathBuf,
    pub(crate) argv: Vec<String>,
}

/// The server doesn't report which processes run in a terminal, so this only ends them.
pub(crate) struct PtyProcessInfo {
    client: PtyClient,
    pub(crate) current: RwLock<Option<ProcessInfo>>,
}

impl PtyProcessInfo {
    pub(crate) fn new(client: PtyClient) -> Self {
        Self {
            client,
            current: RwLock::new(None),
        }
    }

    pub(crate) fn kill_current_process(&self) -> bool {
        self.kill_child_process()
    }

    pub(crate) fn kill_child_process(&self) -> bool {
        self.client.close();
        true
    }

    /// Releasing the terminal's resources already does this.
    pub(crate) fn terminate_child_process(&self) -> bool {
        false
    }

    pub(crate) fn emit_title_changed_if_changed(self: &Arc<Self>, _: &mut Context<Terminal>) {}
}
