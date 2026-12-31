use std::{ffi::OsStr, path::Path};

use serde::Serialize;

/// An agent that speaks the Agent Client Protocol, and is installed without being configured.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct DetectedAgent {
    id: &'static str,
    name: &'static str,
    program: String,
    arguments: &'static [&'static str],
}

struct KnownAgent {
    /// The ID that Zed's registry has for it.
    id: &'static str,
    name: &'static str,
    /// The first one that is installed is used.
    programs: &'static [&'static str],
    arguments: &'static [&'static str],
}

const KNOWN_AGENTS: &[KnownAgent] = &[
    KnownAgent {
        id: "claude-acp",
        name: "Claude Agent",
        programs: &["claude-agent-acp", "claude-code-acp"],
        arguments: &[],
    },
    KnownAgent {
        id: "codex-acp",
        name: "Codex",
        programs: &["codex-acp"],
        arguments: &[],
    },
    KnownAgent {
        id: "gemini",
        name: "Gemini CLI",
        programs: &["gemini"],
        // Newer versions also accept `--acp`.
        arguments: &["--experimental-acp"],
    },
    KnownAgent {
        id: "opencode",
        name: "OpenCode",
        programs: &["opencode"],
        arguments: &["acp"],
    },
];

pub fn detect() -> Vec<DetectedAgent> {
    let Some(search_path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    detect_in(&search_path, Path::new("/"))
}

fn detect_in(search_path: &OsStr, working_directory: &Path) -> Vec<DetectedAgent> {
    KNOWN_AGENTS
        .iter()
        .filter_map(|agent| {
            let program = agent.programs.iter().find_map(|program| {
                which::which_in(program, Some(search_path), working_directory).ok()
            })?;
            Some(DetectedAgent {
                id: agent.id,
                name: agent.name,
                program: program.into_os_string().into_string().ok()?,
                arguments: agent.arguments,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use anyhow::Result;

    use super::*;

    #[test]
    fn test_only_installed_programs_are_detected() -> Result<()> {
        let directory = tempfile::tempdir()?;
        for (name, mode) in [
            ("gemini", 0o755),
            ("claude-code-acp", 0o755),
            ("codex-acp", 0o644),
        ] {
            let path = directory.path().join(name);
            std::fs::write(&path, "#!/bin/sh\n")?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        }
        let agents = detect_in(directory.path().as_os_str(), Path::new("/"));
        let ids = agents.iter().map(|agent| agent.id).collect::<Vec<_>>();
        assert_eq!(ids, ["claude-acp", "gemini"]);
        assert_eq!(
            Path::new(&agents[1].program),
            directory.path().join("gemini")
        );
        assert_eq!(agents[1].arguments, ["--experimental-acp"]);
        Ok(())
    }
}
