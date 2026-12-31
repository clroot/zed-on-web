use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail};
use axum::extract::ws::{Message, WebSocket};
use tokio::time::{Instant, MissedTickBehavior};
use web_transport::{PtyClientMessage, PtyServerMessage};

use crate::{
    pty_manager::{PtyAttachment, PtyManager, PtyUpdate},
    rpc_bridge::{CLOSE_CODE_INTERNAL_ERROR, CLOSE_CODE_NORMAL, CLOSE_CODE_REPLACED, close_socket},
};

const PING_INTERVAL: Duration = Duration::from_secs(10);
/// A client that vanished must not hold up its terminal, which waits for the client to receive
/// the output.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(30);

enum Outcome {
    Finished,
    Disconnected,
    Replaced,
}

/// Connects a browser to one terminal. See `web_transport` for the messages.
pub async fn serve(mut socket: WebSocket, pty_manager: Arc<PtyManager>) {
    let (code, reason) = match serve_requests(&mut socket, &pty_manager).await {
        Ok(Outcome::Finished) => (CLOSE_CODE_NORMAL, String::new()),
        Ok(Outcome::Disconnected) => {
            log::debug!("terminal connection closed");
            (CLOSE_CODE_NORMAL, String::new())
        }
        Ok(Outcome::Replaced) => (CLOSE_CODE_REPLACED, "replaced by a newer connection".into()),
        Err(error) => {
            log::warn!("terminal connection failed: {error:#}");
            (CLOSE_CODE_INTERNAL_ERROR, format!("{error:#}"))
        }
    };
    close_socket(&mut socket, code, reason).await;
}

async fn serve_requests(socket: &mut WebSocket, pty_manager: &PtyManager) -> Result<Outcome> {
    loop {
        let received = tokio::time::timeout(CLIENT_TIMEOUT, socket.recv())
            .await
            .context("the client did not choose a terminal")?;
        let Some(message) = received else {
            return Ok(Outcome::Disconnected);
        };
        let request = match message.context("failed to receive a message")? {
            Message::Text(text) => parse_message(&text)?,
            Message::Binary(_) => bail!("received input before a terminal was chosen"),
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => return Ok(Outcome::Disconnected),
        };
        match request {
            PtyClientMessage::List => {
                let ptys = pty_manager.list();
                send_message(socket, &PtyServerMessage::Listed { ptys }).await?;
            }
            PtyClientMessage::Ping => send_message(socket, &PtyServerMessage::Pong).await?,
            PtyClientMessage::Create { command, size } => {
                let session = match pty_manager.create(command, size).await {
                    Ok(session) => session,
                    Err(error) => {
                        let message = format!("{error:#}");
                        send_message(socket, &PtyServerMessage::Failed { message }).await?;
                        return Ok(Outcome::Finished);
                    }
                };
                let attachment = session.attach(Some(0));
                let pty_id = session.id().to_string();
                let created = PtyServerMessage::Created { pty_id };
                if let Err(error) = send_message(socket, &created).await {
                    // Nothing knows about the terminal, so nothing would ever close it.
                    pty_manager.close(session.id()).await;
                    return Err(error);
                }
                return serve_terminal(socket, pty_manager, attachment).await;
            }
            PtyClientMessage::Attach {
                pty_id,
                size,
                offset,
            } => {
                let Some(session) = pty_manager.get(&pty_id) else {
                    send_message(socket, &PtyServerMessage::NotFound { pty_id }).await?;
                    return Ok(Outcome::Finished);
                };
                let attachment = session.attach(offset);
                session.resize(size);
                let attached = PtyServerMessage::Attached {
                    pty_id,
                    offset: attachment.start_offset,
                    replay_length: attachment.replay_length,
                };
                send_message(socket, &attached).await?;
                return serve_terminal(socket, pty_manager, attachment).await;
            }
            PtyClientMessage::Resize { .. }
            | PtyClientMessage::Acknowledge { .. }
            | PtyClientMessage::Close => bail!("received {request:?} before a terminal was chosen"),
        }
    }
}

async fn serve_terminal(
    socket: &mut WebSocket,
    pty_manager: &PtyManager,
    mut attachment: PtyAttachment,
) -> Result<Outcome> {
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_received = Instant::now();
    loop {
        tokio::select! {
            message = socket.recv() => {
                let Some(message) = message else {
                    return Ok(Outcome::Disconnected);
                };
                last_received = Instant::now();
                match message.context("failed to receive a message")? {
                    Message::Binary(input) => attachment.session().write(input),
                    Message::Text(text) => match parse_message(&text)? {
                        PtyClientMessage::Resize { size } => attachment.session().resize(size),
                        PtyClientMessage::Acknowledge { offset } => attachment.acknowledge(offset),
                        PtyClientMessage::Ping => {
                            send_message(socket, &PtyServerMessage::Pong).await?;
                        }
                        PtyClientMessage::Close => {
                            pty_manager.close(attachment.session().id()).await;
                            return Ok(Outcome::Finished);
                        }
                        message @ (PtyClientMessage::List
                        | PtyClientMessage::Create { .. }
                        | PtyClientMessage::Attach { .. }) => {
                            bail!("received {message:?} after a terminal was chosen")
                        }
                    },
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Close(_) => return Ok(Outcome::Disconnected),
                }
            }
            update = attachment.next_update() => match update? {
                PtyUpdate::Output(output) => send(socket, Message::Binary(output)).await?,
                PtyUpdate::Exited(exit) => {
                    let exited = PtyServerMessage::Exited { exit_code: exit.code };
                    send_message(socket, &exited).await?;
                    pty_manager.close(attachment.session().id()).await;
                    return Ok(Outcome::Finished);
                }
                PtyUpdate::Replaced => return Ok(Outcome::Replaced),
            },
            _ = ping.tick() => {
                if last_received.elapsed() > CLIENT_TIMEOUT {
                    bail!("the client stopped responding");
                }
                send(socket, Message::Ping(Vec::new())).await?;
            }
        }
    }
}

fn parse_message(text: &str) -> Result<PtyClientMessage> {
    serde_json::from_str(text).context("received an invalid message")
}

async fn send_message(socket: &mut WebSocket, message: &PtyServerMessage) -> Result<()> {
    send(socket, Message::Text(serde_json::to_string(message)?)).await
}

async fn send(socket: &mut WebSocket, message: Message) -> Result<()> {
    tokio::time::timeout(CLIENT_TIMEOUT, socket.send(message))
        .await
        .context("timed out sending a message")?
        .context("failed to send a message")
}
