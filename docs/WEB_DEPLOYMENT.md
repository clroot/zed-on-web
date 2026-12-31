# Deploying zed-on-web

zed-on-web runs Zed's interface in a browser. The files, terminals, language servers and agents stay
on the computer that runs `zed_web_server`, which starts Zed's `remote-server` for them.

Anyone who can use the server can read and change the workspace, and run commands as your user. Keep
it on the loopback address, and set `--auth-token` whenever others could reach it.

## Build

You need the Rust toolchain from `rust-toolchain.toml` (including the `wasm32-unknown-unknown`
target), a C compiler, and [Trunk](https://trunkrs.dev/#install). Then run:

```sh
./scripts/build-release.sh
```

This creates two binaries in `dist/zed-on-web/`. Keep them next to each other:

| File             | Purpose                                                               |
| ---------------- | --------------------------------------------------------------------- |
| `zed_web_server` | Serves the client, which is embedded, and its WebSocket endpoints     |
| `remote-server`  | Accesses the workspace. Pass `--remote-server-bin` if it is elsewhere |

They only run on the operating system and architecture that they were built on.

## Run

```sh
./dist/zed-on-web/zed_web_server --workspace ~/projects/example
```

Then open <http://127.0.0.1:7788>.

| Option                  | Default         | Purpose                                                      |
| ----------------------- | --------------- | ------------------------------------------------------------ |
| `--workspace <PATH>`    | none            | The directory to open                                        |
| `--bind <ADDRESS>`      | `127.0.0.1`     | Other addresses require `--auth-token` with `--workspace`    |
| `--port <PORT>`         | `7788`          | The port to listen on                                        |
| `--auth-token <TOKEN>`  | none            | What clients have to present                                 |
| `--dist-dir <PATH>`     | embedded client | Serves the output of `trunk build` from a directory instead  |

`--dist-dir web/dist` is useful while changing the client, because the server doesn't have to be
built again. Without the `embed-web` feature, as with a plain `cargo run`, `web/dist` is the default.
Responses are only compressed if the directory has `.br` and `.gz` files, which `trunk build` alone
doesn't create.

With a token, sign in once per browser by opening `/?token=<TOKEN>`. This sets a cookie that lasts 30
days, or until you change the token:

```sh
token="$(openssl rand -hex 32)"
echo "$token"
./dist/zed-on-web/zed_web_server --workspace ~/projects/example --auth-token "$token"
```

Command-line arguments are visible to other users of the same computer.

One browser can use the workspace at a time. A newer one takes over, and the earlier one shows a
banner for reconnecting.

## Reach it from other devices

Installing the app, working offline and copying to the clipboard need HTTPS, and browsers only accept
Brotli over HTTPS or on localhost. Leave the server on `127.0.0.1` and put one of these in front of it.

### Tailscale Serve

```sh
tailscale serve --bg http://127.0.0.1:7788
tailscale serve status
```

Open the `https://<device>.<tailnet>.ts.net` address that this prints. Only your tailnet can reach it,
but everyone in it can, so set a token if you share the tailnet. Don't use `tailscale funnel`, which
makes the server public, without one.

### Caddy

```caddyfile
zed.example.com {
    reverse_proxy 127.0.0.1:7788
}
```

Caddy obtains the certificate, and forwards WebSockets and the `Host` header as they are. A token is
required: without one, the server rejects host names other than `localhost`, IP addresses and
`*.ts.net`. Other proxies have to keep the `Host` header and set `X-Forwarded-Proto`.

### SSH port forwarding

```sh
ssh -N -L 7788:127.0.0.1:7788 user@host
```

Then open <http://127.0.0.1:7788> on the device that runs this command. Browsers treat this address as
secure, so HTTPS isn't needed.

## Use it on an iPad or iPhone

1. Open the HTTPS address in Safari. With a token, open `/?token=<TOKEN>`.
2. Choose **Share → Add to Home Screen**.
3. Open the app from the Home Screen. If it asks for the token, it doesn't share Safari's cookies. Make
   sure that you were signed in when you added it, then remove it and add it again.

As an installed app, it uses the whole screen and receives shortcuts that Safari otherwise keeps.

**Terminal keys.** On touch screens, terminals show buttons for Esc, Tab, Ctrl, the arrow keys and some
symbols. The keyboard button in the status bar shows and hides them, and the browser remembers it.

**Shortcuts in browser tabs.** These work where the browser takes the usual ones:

| Action              | Usual shortcut | In a browser tab |
| ------------------- | -------------- | ---------------- |
| Close the tab       | `Cmd+W`        | `Alt+W`          |
| New file            | `Cmd+N`        | `Alt+N`          |
| Reopen a closed tab | `Cmd+Shift+T`  | `Alt+Shift+T`    |

**Screen.** Run `zed_web: toggle keep screen on` from the command palette to keep the screen from
turning off while the app is visible.

**Connection.** When the connection is lost, a banner appears at the top while the app reconnects. Tap
**Reconnect** to try again immediately. Terminals keep running on the server in the meantime.

**Saved data.** Trusted projects, the terminal keys and settings such as Vim mode are kept in the
browser's `localStorage`, separately for every address. Clearing the site's data resets them.

## Configure agents

Agents run on the server and speak the [Agent Client Protocol](https://agentclientprotocol.com). These
are offered if they are on the `PATH` of `zed_web_server`:

| Agent        | Program                                   |
| ------------ | ----------------------------------------- |
| Claude Agent | `claude-agent-acp` or `claude-code-acp`   |
| Codex        | `codex-acp`                               |
| Gemini CLI   | `gemini`                                  |
| OpenCode     | `opencode`                                |

Sign in to the agent on the server first, then reload the page. Services such as launchd and systemd
start with a shorter `PATH` than your shell, so you may have to set it there.

Add others, or change how these are started, in the settings file of Zed on the server
(`~/.config/zed/settings.json`):

```json
{
  "agent_servers": {
    "gemini": {
      "type": "custom",
      "command": "gemini",
      "args": ["--acp"],
      "env": {}
    }
  }
}
```

## Troubleshooting

- **"Open /?token=<TOKEN> to sign in"**: the cookie is missing or the token has changed.
- **"Start zed_web_server with --auth-token to use this host name"**: see [Caddy](#caddy).
- **"could not find remote-server"**: keep it next to `zed_web_server`, or pass `--remote-server-bin`.
- **The page stays at "Loading"**: the client needs WebGPU or WebGL 2. Check the browser's console.
- **More detail**: start the server with `RUST_LOG=debug`.
