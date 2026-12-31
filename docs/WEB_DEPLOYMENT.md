# Deploying zed-on-web

zed-on-web runs Zed's interface in a browser. The files, terminals, language servers and agents stay
on the computer that runs `zed_web_server`, which starts Zed's `remote-server` for them.

Anyone who can use the server can read and change your files, and run commands as your user, even if
it was started without a project. Keep it on the loopback address, and set `--auth-token` whenever
others could reach it.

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
| `remote-server`  | Accesses the projects. Pass `--remote-server-bin` if it is elsewhere  |

They only run on the operating system and architecture that they were built on.

## Run

```sh
./dist/zed-on-web/zed_web_server
```

Then open <http://127.0.0.1:7788>, and [choose a project](#open-projects). Two options change which
ones there are to choose from:

```sh
# Opens this project unless the address names another one.
./dist/zed-on-web/zed_web_server --workspace ~/projects/example

# Only opens what is inside of this directory.
./dist/zed-on-web/zed_web_server --root-dir ~/projects
```

| Option                       | Default         | Purpose                                                     |
| ---------------------------- | --------------- | ----------------------------------------------------------- |
| `--workspace <PATH>`         | none            | The project to open by default                              |
| `--root-dir <PATH>`          | none            | The directory that all projects have to be in               |
| `--bind <ADDRESS>`           | `127.0.0.1`     | Other addresses require `--auth-token`                      |
| `--port <PORT>`              | `7788`          | The port to listen on                                       |
| `--auth-token <TOKEN>`       | none            | What clients have to present                                |
| `--remote-server-bin <PATH>` | see above       | The `remote-server` to use                                  |
| `--dist-dir <PATH>`          | embedded client | Serves the output of `trunk build` from a directory instead |

`--root-dir` applies to browsing directories, opening projects, and where terminals and agents start.
Links and `..` can't lead out of it. It is not a sandbox: commands in a terminal, agents, and links
inside of a project still reach everything that your user can.

`--dist-dir web/dist` is useful while changing the client, because the server doesn't have to be
built again. Without the `embed-web` feature, as with a plain `cargo run`, `web/dist` is the default.
Responses are only compressed if the directory has `.br` and `.gz` files, which `trunk build` alone
doesn't create.

With a token, sign in once per browser by opening `/?token=<TOKEN>`. This sets a cookie that lasts 30
days, or until you change the token:

```sh
token="$(openssl rand -hex 32)"
echo "$token"
./dist/zed-on-web/zed_web_server --auth-token "$token"
```

Command-line arguments are visible to other users of the same computer.

## Open projects

Without `--workspace`, opening the server's address shows the project picker. Later, open it with
`Cmd+O` (`Ctrl+K Ctrl+O` on other systems than Apple's), by clicking the project's name in the status
bar, or by running `zed_web: open project` from the command palette.

It lists recent projects, and the folders of the server. Type part of a name to filter them, or a path
such as `~/projects/` to go there.

| Key                              | Action                                                      |
| -------------------------------- | ----------------------------------------------------------- |
| `Enter`                          | Goes into the folder, or opens a recent project             |
| `Tab`                            | Goes into the folder, also for recent projects              |
| `Cmd+Enter` or `Ctrl+Enter`      | Opens the selected folder in this tab                       |
| `Cmd+Shift+Enter` or `Ctrl+Shift+Enter` | Opens the selected folder in a new tab               |

The address of a page names its project, so you can bookmark it: `/?folder=/home/me/projects/example`.
It may start with `~/`, and special characters have to be URL-encoded. To sign in at the same time, add
`&token=<TOKEN>`.

**Several projects at once.** Every tab has a session of its own with a separate `remote-server`, so
different projects, or the same one, can be open in several tabs and devices. A `remote-server` starts
when a tab connects, and exits ten minutes after its tab was closed. Up to 16 can run at once: beyond
that, the one that has been without a tab for the longest ends to make room for the next.

**Terminals.** They keep running when their tab is closed, and come back the next time that their
project is opened. Terminals that another tab shows stay there.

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
| New tab at `/`      | `Cmd+Shift+N`  | `Alt+Shift+N`    |
| Reopen a closed tab | `Cmd+Shift+T`  | `Alt+Shift+T`    |

**Screen.** Run `zed_web: toggle keep screen on` from the command palette to keep the screen from
turning off while the app is visible.

**Connection.** When the connection is lost, a banner appears at the top while the app reconnects. Tap
**Reconnect** to try again immediately. Terminals keep running on the server in the meantime.

**Saved data.** Recent and trusted projects, the terminal keys and settings such as Vim mode are kept in the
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
- **"… is outside of the server's --root-dir"**: open a folder inside of it, or change `--root-dir`.
- **"16 projects are already open"**: close a tab that you no longer need.
- **"could not find remote-server"**: keep it next to `zed_web_server`, or pass `--remote-server-bin`.
- **The page stays at "Loading"**: the client needs WebGPU or WebGL 2. Check the browser's console.
- **More detail**: start the server with `RUST_LOG=debug`.
