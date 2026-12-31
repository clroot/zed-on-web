//! Connects a terminal to a PTY on the server, like Alacritty's event loop does for local ones.

use std::{borrow::Cow, sync::Arc};

use anyhow::Result;
use futures::{
    FutureExt as _, StreamExt as _,
    channel::mpsc::{UnboundedReceiver, UnboundedSender},
    select_biased,
};
use gpui::{BackgroundExecutor, Task};
use web_transport::{PtyClient, PtyEvent as WebPtyEvent, PtyRequest, PtySize};

use super::{AlacrittyTermLock, OutputParser};
use crate::{ExitStatus, PtyEvent, TerminalBackendEvent, TerminalBounds, pty_info::PtyProcessInfo};

/// Clears the screen and scrollback, and resets all modes.
const RESET_SEQUENCE: &[u8] = b"\x1bc\x1b[3J";
const LOST_MESSAGE: &[u8] =
    b"\r\n\x1b[0m\x1b[31mThis terminal has ended, because the server was restarted.\x1b[0m\r\n";

pub(crate) struct PtySender {
    client: PtyClient,
    _event_task: Task<()>,
}

impl PtySender {
    pub(crate) fn notify(&self, input: impl Into<Cow<'static, [u8]>>) {
        self.client.write(input.into().into_owned());
    }

    pub(crate) fn resize(&self, bounds: TerminalBounds) {
        self.client.resize(pty_size(bounds));
    }

    pub(crate) fn shutdown(&self) {
        self.client.close();
    }

    pub(crate) fn detach(&self) {
        self.client.detach();
    }
}

fn pty_size(bounds: TerminalBounds) -> PtySize {
    PtySize {
        columns: u16::try_from(bounds.num_columns()).unwrap_or(u16::MAX),
        rows: u16::try_from(bounds.num_lines()).unwrap_or(u16::MAX),
    }
}

/// `term_events` receives what `term` reports, which is passed on to `events_tx`.
pub(crate) async fn open_pty(
    request: PtyRequest,
    bounds: TerminalBounds,
    term: Arc<AlacrittyTermLock>,
    term_events: UnboundedReceiver<PtyEvent>,
    events_tx: UnboundedSender<PtyEvent>,
    executor: BackgroundExecutor,
) -> Result<(PtySender, PtyProcessInfo)> {
    let (client, web_events) = PtyClient::open(request, pty_size(bounds)).await?;
    let event_loop = EventLoop {
        client: client.clone(),
        term,
        parser: OutputParser::new(),
        term_events,
        events_tx,
    };
    let event_task = executor.spawn(event_loop.run(web_events, executor.clone()));
    let info = PtyProcessInfo::new(client.clone());
    Ok((
        PtySender {
            client,
            _event_task: event_task,
        },
        info,
    ))
}

struct EventLoop {
    client: PtyClient,
    term: Arc<AlacrittyTermLock>,
    parser: OutputParser,
    term_events: UnboundedReceiver<PtyEvent>,
    events_tx: UnboundedSender<PtyEvent>,
}

impl EventLoop {
    async fn run(
        mut self,
        mut web_events: UnboundedReceiver<WebPtyEvent>,
        executor: BackgroundExecutor,
    ) {
        loop {
            let remaining_sync_time = self.parser.remaining_sync_time();
            let mut sync_timeout = std::pin::pin!(
                async {
                    match remaining_sync_time {
                        Some(duration) => executor.timer(duration).await,
                        None => std::future::pending().await,
                    }
                }
                .fuse()
            );
            select_biased! {
                event = web_events.next() => match event {
                    Some(event) => self.handle_event(event),
                    // The client has reported why it ended.
                    None => return,
                },
                event = self.term_events.next() => {
                    if let Some(event) = event {
                        self.forward(event);
                    }
                }
                _ = sync_timeout => {
                    self.parser.stop_sync(&mut self.term.lock());
                    self.forward_term_events(false);
                    self.send(TerminalBackendEvent::Wakeup);
                }
            }
        }
    }

    fn handle_event(&mut self, event: WebPtyEvent) {
        match event {
            WebPtyEvent::Output {
                bytes,
                end_offset,
                is_replay,
            } => {
                self.parser.advance(&mut self.term.lock(), &bytes);
                self.client.acknowledge(end_offset);
                self.forward_term_events(is_replay);
                self.send(TerminalBackendEvent::Wakeup);
            }
            WebPtyEvent::Reset => {
                self.parser = OutputParser::new();
                self.write_message(RESET_SEQUENCE);
            }
            WebPtyEvent::Exited { exit_code } => {
                self.parser.stop_sync(&mut self.term.lock());
                let status = ExitStatus::from_code(exit_code);
                self.send(TerminalBackendEvent::ChildExit(status));
            }
            WebPtyEvent::Lost => self.write_message(LOST_MESSAGE),
        }
    }

    fn write_message(&mut self, message: &[u8]) {
        self.parser.advance(&mut self.term.lock(), message);
        self.forward_term_events(true);
        self.send(TerminalBackendEvent::Wakeup);
    }

    /// Programs have already received the responses to replayed queries. Sending those again would
    /// make them appear as input.
    fn forward_term_events(&mut self, is_replay: bool) {
        while let Ok(event) = self.term_events.try_recv() {
            let PtyEvent::Event(backend_event, _) = &event;
            let has_side_effect = match backend_event {
                TerminalBackendEvent::ClipboardStore(_)
                | TerminalBackendEvent::ClipboardLoad(_)
                | TerminalBackendEvent::ColorRequest(..)
                | TerminalBackendEvent::PtyWrite(_)
                | TerminalBackendEvent::TextAreaSizeRequest(_)
                | TerminalBackendEvent::Bell => true,
                TerminalBackendEvent::MouseCursorDirty
                | TerminalBackendEvent::Title(_)
                | TerminalBackendEvent::ResetTitle
                | TerminalBackendEvent::CursorBlinkingChange
                | TerminalBackendEvent::Wakeup
                | TerminalBackendEvent::Exit
                | TerminalBackendEvent::ChildExit(_) => false,
            };
            if !is_replay || !has_side_effect {
                self.forward(event);
            }
        }
    }

    fn send(&self, event: TerminalBackendEvent) {
        self.forward(PtyEvent::Event(event, 0));
    }

    fn forward(&self, event: PtyEvent) {
        if self.events_tx.unbounded_send(event).is_err() {
            log::debug!("ignoring an event of a terminal that is gone");
        }
    }
}
