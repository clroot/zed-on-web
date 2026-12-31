//! An agent for tests that always behaves the same, and speaks the real Agent Client Protocol
//! (version 1) over stdio. Configure it in the `agent_servers` settings to try the agent panel
//! without an account.
//!
//! For every prompt, it streams Markdown, asks for permission to append a line to a file, and does
//! so through the client. The file is the first one that the prompt mentions, or `hello.txt`. A
//! prompt that contains `crash` makes it exit with code 3.

use std::{
    collections::VecDeque,
    io::{BufRead as _, StdinLock, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

const CHUNK_DELAY: Duration = Duration::from_millis(20);
const ADDED_LINE: &str = "모의 에이전트가 추가한 줄\n";
const CRASH_EXIT_CODE: i32 = 3;

struct Agent {
    input: StdinLock<'static>,
    /// Requests that arrived while waiting for a response.
    pending: VecDeque<Value>,
    next_request_id: u64,
    working_directory: PathBuf,
}

enum Permission {
    Allowed,
    Rejected,
    Cancelled,
}

fn main() -> Result<()> {
    eprintln!("mock agent started");
    let mut agent = Agent {
        input: std::io::stdin().lock(),
        pending: VecDeque::new(),
        next_request_id: 1,
        working_directory: PathBuf::new(),
    };
    while let Some(message) = agent.next_message()? {
        agent.handle_message(&message)?;
    }
    Ok(())
}

impl Agent {
    /// Returns `None` once the client has closed the connection.
    fn next_message(&mut self) -> Result<Option<Value>> {
        match self.pending.pop_front() {
            Some(message) => Ok(Some(message)),
            None => self.read_message(),
        }
    }

    fn read_message(&mut self) -> Result<Option<Value>> {
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let message =
            serde_json::from_str(&line).with_context(|| format!("invalid message {line:?}"))?;
        Ok(Some(message))
    }

    fn send(&self, message: Value) -> Result<()> {
        let mut output = std::io::stdout().lock();
        writeln!(output, "{message}")?;
        Ok(output.flush()?)
    }

    fn respond(&self, request: &Value, result: Value) -> Result<()> {
        self.send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
    }

    /// Returns the result, or the error of a request that failed.
    fn request(&mut self, method: &str, params: Value) -> Result<Result<Value, Value>> {
        let id = self.next_request_id;
        self.next_request_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        loop {
            let message = self
                .read_message()?
                .context("the client left during a request")?;
            if message.get("method").is_some() {
                self.pending.push_back(message);
            } else if message["id"] == id {
                return Ok(match message.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(message["result"].clone()),
                });
            }
        }
    }

    fn handle_message(&mut self, message: &Value) -> Result<()> {
        match message["method"].as_str() {
            Some("initialize") => self.respond(
                message,
                json!({
                    "protocolVersion": 1,
                    "agentInfo": {
                        "name": "mock-acp-agent",
                        "title": "Mock Agent",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "agentCapabilities": {
                        "promptCapabilities": { "embeddedContext": true },
                    },
                    "authMethods": [],
                }),
            ),
            Some("session/new") => {
                self.working_directory = message["params"]["cwd"]
                    .as_str()
                    .context("no working directory")?
                    .into();
                self.respond(message, json!({ "sessionId": "mock-session" }))
            }
            Some("session/prompt") => {
                let stop_reason = self.run_turn(&message["params"])?;
                self.respond(message, json!({ "stopReason": stop_reason }))
            }
            _ if message.get("id").is_some() => self.send(json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": { "code": -32601, "message": "Method not found" },
            })),
            _ => Ok(()),
        }
    }

    fn run_turn(&mut self, params: &Value) -> Result<&'static str> {
        let session_id = params["sessionId"].as_str().context("no session")?;
        let prompt = params["prompt"].as_array().context("no prompt")?;
        if prompt
            .iter()
            .filter_map(|block| block["text"].as_str())
            .any(|text| text.contains("crash"))
        {
            eprintln!("mock agent was asked to crash");
            std::process::exit(CRASH_EXIT_CODE);
        }
        let mentioned_file = prompt.iter().find_map(mentioned_file);
        let path = mentioned_file
            .clone()
            .unwrap_or_else(|| self.working_directory.join("hello.txt"));
        let name = path
            .file_name()
            .context("the path has no file name")?
            .to_string_lossy()
            .into_owned();

        let source = match mentioned_file {
            Some(_) => "언급된 파일",
            None => "기본 파일",
        };
        self.stream_text(
            session_id,
            &format!(
                "## 안녕하세요\n\n**모의 에이전트**입니다. {source} `{name}`에 한 줄을 추가합니다.\n\n\
                 ```rust\nfn main() {{\n    println!(\"안녕\");\n}}\n```\n\n"
            ),
        )?;

        let tool_call_id = format!("edit-{}", self.next_request_id);
        self.update(
            session_id,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": tool_call_id,
                "title": format!("Edit {name}"),
                "kind": "edit",
                "status": "pending",
                "locations": [{ "path": path }],
            }),
        )?;
        let status = match self.request_permission(session_id, &tool_call_id)? {
            Permission::Allowed => {
                let content = self.append_line(session_id, &path)?;
                self.update_tool_call(session_id, &tool_call_id, "completed", content)?;
                "파일을 수정했습니다. **변경 사항을 검토**해 주세요."
            }
            Permission::Rejected => {
                self.update_tool_call(session_id, &tool_call_id, "failed", json!([]))?;
                "수정이 거부되어 파일을 그대로 두었습니다."
            }
            Permission::Cancelled => return Ok("cancelled"),
        };
        self.stream_text(session_id, status)?;
        Ok("end_turn")
    }

    fn update(&self, session_id: &str, update: Value) -> Result<()> {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": session_id, "update": update },
        }))
    }

    fn update_tool_call(
        &self,
        session_id: &str,
        tool_call_id: &str,
        status: &str,
        content: Value,
    ) -> Result<()> {
        self.update(
            session_id,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": tool_call_id,
                "status": status,
                "content": content,
            }),
        )
    }

    /// Divides the text without regard to words, so that Markdown arrives incomplete.
    fn stream_text(&self, session_id: &str, text: &str) -> Result<()> {
        let characters = text.chars().collect::<Vec<_>>();
        for chunk in characters.chunks(7) {
            self.update(
                session_id,
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": chunk.iter().collect::<String>() },
                }),
            )?;
            std::thread::sleep(CHUNK_DELAY);
        }
        Ok(())
    }

    fn request_permission(&mut self, session_id: &str, tool_call_id: &str) -> Result<Permission> {
        let response = self.request(
            "session/request_permission",
            json!({
                "sessionId": session_id,
                "toolCall": { "toolCallId": tool_call_id },
                "options": [
                    { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "reject", "name": "Reject", "kind": "reject_once" },
                ],
            }),
        )?;
        let outcome = match &response {
            Ok(result) => &result["outcome"],
            Err(error) => bail!("the permission request failed: {error}"),
        };
        Ok(match outcome["optionId"].as_str() {
            Some("allow") => Permission::Allowed,
            Some(_) => Permission::Rejected,
            None => Permission::Cancelled,
        })
    }

    /// Returns the content of the tool call.
    fn append_line(&mut self, session_id: &str, path: &Path) -> Result<Value> {
        let read = self.request(
            "fs/read_text_file",
            json!({ "sessionId": session_id, "path": path }),
        )?;
        let old_text = match read {
            Ok(result) => result["content"]
                .as_str()
                .context("no content")?
                .to_string(),
            Err(error) => bail!("could not read {}: {error}", path.display()),
        };
        let new_text = format!("{old_text}{ADDED_LINE}");
        let written = self.request(
            "fs/write_text_file",
            json!({ "sessionId": session_id, "path": path, "content": new_text }),
        )?;
        if let Err(error) = written {
            bail!("could not write {}: {error}", path.display());
        }
        Ok(json!([{
            "type": "diff",
            "path": path,
            "oldText": old_text,
            "newText": new_text,
        }]))
    }
}

fn mentioned_file(block: &Value) -> Option<PathBuf> {
    let uri = block["uri"]
        .as_str()
        .or_else(|| block["resource"]["uri"].as_str())?;
    let path = uri.strip_prefix("file://")?;
    Some(path.split(['?', '#']).next()?.into())
}
