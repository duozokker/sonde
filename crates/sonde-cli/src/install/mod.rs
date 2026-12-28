//! `sonde install`: register `sonde mcp` in agent configs without disturbing
//! anything else. Every edit is checked by parsing both versions and comparing them
//! with our entry taken out; a mismatch writes nothing.

mod json;
mod text;

use crate::args::{AgentChoice, EnvLookup, var};
use serde::Serialize;
use sonde_proto::{ErrorCode, SondeError, SondeResult};
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Name of our entry in every agent config.
pub(crate) const NAME: &str = "sonde";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Claude,
    Codex,
    Opencode,
    Hermes,
    Cursor,
    Gemini,
}

impl AgentKind {
    pub const ALL: [Self; 6] = [
        Self::Claude,
        Self::Codex,
        Self::Opencode,
        Self::Hermes,
        Self::Cursor,
        Self::Gemini,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::Hermes => "hermes",
            Self::Cursor => "cursor",
            Self::Gemini => "gemini",
        }
    }

    /// Config file and whether the agent appears to be installed.
    fn locate(self, home: &Path, env: &EnvLookup) -> (PathBuf, bool) {
        let dir = |name: &str, fallback: &str| {
            var(env, name).map_or_else(|| home.join(fallback), PathBuf::from)
        };
        match self {
            Self::Claude => {
                let custom = var(env, "CLAUDE_CONFIG_DIR").map(PathBuf::from);
                let file = custom.as_deref().unwrap_or(home).join(".claude.json");
                let found =
                    file.exists() || custom.unwrap_or_else(|| home.join(".claude")).is_dir();
                (file, found)
            }
            Self::Codex => {
                let d = dir("CODEX_HOME", ".codex");
                (d.join("config.toml"), d.is_dir())
            }
            Self::Opencode => {
                let d = dir("XDG_CONFIG_HOME", ".config").join("opencode");
                let (plain, jsonc) = (d.join("opencode.json"), d.join("opencode.jsonc"));
                let file = if !plain.exists() && jsonc.exists() {
                    jsonc
                } else {
                    plain
                };
                (file, d.is_dir())
            }
            Self::Hermes => {
                let d = dir("HERMES_HOME", ".hermes");
                (d.join("config.yaml"), d.is_dir())
            }
            Self::Cursor => {
                let d = home.join(".cursor");
                (d.join("mcp.json"), d.is_dir())
            }
            Self::Gemini => {
                let d = home.join(".gemini");
                (d.join("settings.json"), d.is_dir())
            }
        }
    }

    fn format(self) -> Format {
        match self {
            Self::Codex => Format::Toml,
            Self::Hermes => Format::Yaml,
            Self::Opencode => Format::Json("mcp"),
            Self::Claude | Self::Cursor | Self::Gemini => Format::Json("mcpServers"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Format {
    /// Holds the key of the server map.
    Json(&'static str),
    Toml,
    Yaml,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallAction {
    Installed,
    WouldInstall,
    /// A sonde entry is already there and was left alone.
    Unchanged,
    Removed,
    WouldRemove,
    /// Nothing to remove.
    Absent,
    /// The agent was not found on this machine.
    Skipped,
    /// A `sonde` entry that is not ours; left alone.
    Conflict,
    Error,
}

#[derive(Debug, Serialize)]
pub struct InstallReport {
    pub agent: AgentKind,
    pub path: PathBuf,
    pub action: InstallAction,
    pub backup: Option<PathBuf>,
    pub detail: Option<String>,
    /// The entry that is (or would be) added.
    pub entry: Option<String>,
}

impl InstallReport {
    pub(crate) fn failed(&self) -> bool {
        matches!(self.action, InstallAction::Conflict | InstallAction::Error)
    }
}

/// What an edit decided.
#[derive(Debug)]
pub(crate) enum Edit {
    Change {
        text: String,
        entry: String,
    },
    /// Already present; holds the registered command.
    Present(String),
    Absent,
    /// The entry under our name runs something else.
    Foreign,
}

/// Is `command args…` a `sonde mcp` registration, ours or hand-written?
pub(crate) fn is_ours(command: &str, args: &[&str], ours: &str) -> bool {
    let stem = Path::new(command).file_stem().and_then(|s| s.to_str());
    args.first() == Some(&"mcp") && (command == ours || stem == Some(NAME))
}

pub(crate) fn manual(why: &str) -> SondeError {
    SondeError::new(
        ErrorCode::Conflict,
        format!("cannot edit this file safely: {why}"),
    )
    .with_fix("Add the `sonde mcp` server to this file by hand; nothing was written.")
}

fn edit(
    format: Format,
    agent: AgentKind,
    text: &str,
    command: &str,
    remove: bool,
) -> SondeResult<Edit> {
    match format {
        Format::Json(container) => json::edit(agent, container, text, command, remove),
        Format::Toml => text::toml_edit(text, command, remove),
        Format::Yaml => text::yaml_edit(text, command, remove),
    }
}

/// Keep the original. The copy has the same permissions: configs can hold keys.
fn backup(path: &Path) -> SondeResult<PathBuf> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut n = 0u32;
    loop {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".sonde-backup-{millis}-{n}"));
        let target = PathBuf::from(name);
        if !target.exists() {
            fs::copy(path, &target)?;
            return Ok(target);
        }
        n += 1;
    }
}

/// Replace atomically, keeping permissions. New files are private.
fn write_atomic(path: &Path, text: &str) -> SondeResult<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".sonde-tmp-{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = (|| {
        let mut file = options.open(&tmp)?;
        file.write_all(text.as_bytes())?;
        if let Ok(meta) = fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(result?)
}

fn apply(
    agent: AgentKind,
    path: &Path,
    command: &str,
    dry_run: bool,
    remove: bool,
    report: &mut InstallReport,
) -> SondeResult<InstallAction> {
    // Write through a dotfile symlink instead of replacing it with a plain file.
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let original = match fs::read_to_string(&real) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if remove && original.is_none() {
        return Ok(InstallAction::Absent);
    }
    let text = original.as_deref().unwrap_or_default();
    Ok(match edit(agent.format(), agent, text, command, remove)? {
        Edit::Absent => InstallAction::Absent,
        Edit::Present(registered) => {
            if registered != command {
                report.detail = Some(format!(
                    "kept the existing entry, which runs `{registered}`; --uninstall first to replace it"
                ));
            }
            InstallAction::Unchanged
        }
        Edit::Foreign => {
            report.detail = Some(
                "an entry named `sonde` runs something else; rename or remove it first".into(),
            );
            InstallAction::Conflict
        }
        Edit::Change { text, entry } => {
            report.entry = (!remove).then_some(entry);
            if !dry_run {
                if original.is_some() {
                    report.backup = Some(backup(&real)?);
                }
                write_atomic(&real, &text)?;
            }
            match (remove, dry_run) {
                (false, false) => InstallAction::Installed,
                (false, true) => InstallAction::WouldInstall,
                (true, false) => InstallAction::Removed,
                (true, true) => InstallAction::WouldRemove,
            }
        }
    })
}

/// One report per selected agent; one broken file does not stop the others.
pub(crate) fn run(
    choice: AgentChoice,
    dry_run: bool,
    remove: bool,
    env: &EnvLookup,
    command: &str,
) -> SondeResult<Vec<InstallReport>> {
    let home = var(env, "HOME")
        .or_else(|| var(env, "USERPROFILE"))
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .ok_or_else(|| {
            SondeError::new(ErrorCode::NotConfigured, "cannot find the home directory")
                .with_fix("Set HOME to an absolute path.")
        })?;
    let explicit = match choice {
        AgentChoice::Claude => Some(AgentKind::Claude),
        AgentChoice::Codex => Some(AgentKind::Codex),
        AgentChoice::Opencode => Some(AgentKind::Opencode),
        AgentChoice::Hermes => Some(AgentKind::Hermes),
        AgentChoice::Cursor => Some(AgentKind::Cursor),
        AgentChoice::Gemini => Some(AgentKind::Gemini),
        AgentChoice::All => None,
    };
    let agents = explicit.map_or_else(|| AgentKind::ALL.to_vec(), |a| vec![a]);
    Ok(agents
        .into_iter()
        .map(|agent| {
            let (path, found) = agent.locate(&home, env);
            let mut report = InstallReport {
                agent,
                path: path.clone(),
                action: InstallAction::Skipped,
                backup: None,
                detail: None,
                entry: None,
            };
            if explicit.is_none() && !found {
                report.detail = Some("not found on this machine".into());
                return report;
            }
            match apply(agent, &path, command, dry_run, remove, &mut report) {
                Ok(action) => report.action = action,
                Err(e) => {
                    report.action = InstallAction::Error;
                    report.detail = Some(match &e.fix {
                        Some(fix) => format!("{} {fix}", e.message),
                        None => e.message.clone(),
                    });
                }
            }
            report
        })
        .collect())
}
