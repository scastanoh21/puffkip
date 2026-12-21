//! Local agent and launcher detection, coverage check and setup preview.
//!
//! Detection inspects only absolute `PATH` directories for executable files and
//! checks whether known client config paths exist. It never executes a tool,
//! reads config contents or exposes local paths.
use crate::origin;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, Write},
    path::Path,
};
/// Commands for detecting agents, checking coverage and managing launchers.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Detect local agent executables, launcher tools and client configs.
    Detect,
    /// Show effective coverage together with local agent detection.
    Check,
    /// Preview or apply managed agent and launcher setup.
    Setup {
        #[command(flatten)]
        options: PlanArgs,
    },
    /// Preview or repair managed agent and launcher setup.
    Repair {
        #[command(flatten)]
        options: PlanArgs,
    },
}
/// Shared setup and repair options. Preview is the default.
#[derive(Args, Debug, Clone)]
pub struct PlanArgs {
    /// Installation scope.
    #[arg(long, value_parser = ["manual", "global", "project"], default_value = "manual")]
    pub scope: String,
    /// Managed shell PATH block; only valid with global scope.
    #[arg(long, value_parser = ["bash", "zsh"])]
    pub shell: Option<String>,
    /// Managed shim profile.
    #[arg(long, value_enum, default_value = "extended")]
    pub profile: crate::integrations::Profile,
    /// Apply the preview instead of only printing it.
    #[arg(long)]
    pub yes: bool,
}
/// Execute one agents command.
pub fn execute(cmd: Command, json: bool) -> io::Result<i32> {
    match cmd {
        Command::Detect => {
            let value = detection();
            if json {
                println!("{value}");
            } else {
                let mut lines = Vec::new();
                render(&value, &mut lines);
                print(&lines)?;
            }
            Ok(0)
        }
        Command::Check => check(json),
        Command::Setup { options } => plan(options, false, json),
        Command::Repair { options } => plan(options, true, json),
    }
}
fn plan(options: PlanArgs, repair: bool, json: bool) -> io::Result<i32> {
    validate(&options)?;
    crate::integrations::agents_plan(
        &options.scope,
        options.shell.as_deref(),
        options.profile,
        options.yes,
        json,
        repair,
    )
}
fn validate(options: &PlanArgs) -> io::Result<()> {
    if !matches!(options.scope.as_str(), "manual" | "global" | "project") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--scope must be manual, global or project",
        ));
    }
    if options.shell.is_some() && options.scope != "global" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--shell requires --scope global",
        ));
    }
    Ok(())
}
fn check(json: bool) -> io::Result<i32> {
    let coverage = crate::coverage::report();
    let detect = detection();
    if json {
        println!("{}", json!({"coverage": coverage, "detection": detect}));
    } else {
        let mut lines = crate::coverage::render(&coverage);
        render(&detect, &mut lines);
        print(&lines)?;
    }
    Ok(0)
}
fn detection() -> Value {
    let path = env::var_os("PATH");
    let home = env::var_os("HOME").map(std::path::PathBuf::from);
    detection_from(path.as_deref(), home.as_deref())
}
fn detection_from(path_env: Option<&OsStr>, home: Option<&Path>) -> Value {
    let agents: Vec<Value> = origin::CATALOG
        .iter()
        .map(|agent| {
            json!({
                "name": agent.name, "label": agent.label,
                "executable": executable_in(agent.name, path_env),
                "config": config_present_in(agent.name, home),
                "recipes": {
                    "agent": format!("puffkip agent -- {}", agent.name),
                    "herdr": format!("puffkip herdr run -- {}", agent.name),
                    "orca": "puffkip shims path",
                },
                "mcp": "independent",
            })
        })
        .collect();
    json!({
        "agents": agents,
        "launchers": {
            "herdr": {"name": "hc", "executable": executable_in("hc", path_env)},
            "orca": {"name": "orca", "executable": executable_in("orca", path_env)},
        },
        "mcp": "independent",
    })
}
fn executable_in(name: &str, path_env: Option<&OsStr>) -> bool {
    let Some(path) = path_env else { return false };
    env::split_paths(path).any(|dir| {
        dir.is_absolute()
            && fs::metadata(dir.join(name))
                .map(|m| m.is_file() && crate::adapters::is_executable(&m))
                .unwrap_or(false)
    })
}
fn config_present_in(name: &str, home: Option<&Path>) -> bool {
    let Some(home) = home.filter(|p| p.is_absolute()) else {
        return false;
    };
    let paths: &[&str] = match name {
        "claude" => &[".claude.json", ".claude"],
        "codex" => &[".codex/config.toml", ".codex"],
        "opencode" => &[".config/opencode/opencode.json", ".config/opencode"],
        "pi" => &[".pi/agent/mcp.json", ".pi/agent"],
        "agy" => &[".gemini/config/mcp_config.json", ".gemini/antigravity-cli"],
        "omp" => &[".omp", ".config/omp"],
        _ => &[],
    };
    paths.iter().any(|path| home.join(path).exists())
}
fn render(value: &Value, out: &mut Vec<String>) {
    let yes = |v: &Value| {
        if v.as_bool() == Some(true) {
            "yes"
        } else {
            "no"
        }
    };
    out.push("Agents".to_string());
    for agent in value["agents"].as_array().into_iter().flatten() {
        let name = agent["name"].as_str().unwrap_or("?");
        let label = agent["label"].as_str().unwrap_or("?");
        out.push(format!(
            "  {name} ({label}) executable={} config={} mcp=independent",
            yes(&agent["executable"]),
            yes(&agent["config"])
        ));
        for (kind, key) in [("direct", "agent"), ("herdr", "herdr"), ("orca ", "orca")] {
            out.push(format!(
                "    {kind}  {}",
                agent["recipes"][key].as_str().unwrap_or("")
            ));
        }
    }
    out.push("Launchers".to_string());
    for (kind, tool) in [("herdr", "hc"), ("orca", "orca")] {
        let hit = yes(&value["launchers"][kind]["executable"]);
        out.push(format!("  {kind} ({tool}) executable={hit}"));
    }
    out.push("MCP is independent of agent and launcher setup.".to_string());
}
fn print(lines: &[String]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    for line in lines {
        writeln!(stdout, "{line}")?;
    }
    stdout.flush()
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn args(scope: &str, shell: Option<&str>) -> PlanArgs {
        PlanArgs {
            scope: scope.into(),
            shell: shell.map(Into::into),
            profile: crate::integrations::Profile::Extended,
            yes: false,
        }
    }
    fn executable(path: &Path, mode: u32) {
        fs::write(path, b"fixture").expect("fixture");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("mode");
    }
    #[test]
    fn path_detection_uses_only_absolute_executable_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        executable(&dir.path().join("synthetic-agent"), 0o755);
        let absolute = dir.path().as_os_str();
        assert!(executable_in("synthetic-agent", Some(absolute)));
        assert!(!executable_in("missing-agent", Some(absolute)));
        assert!(!executable_in("synthetic-agent", Some(OsStr::new("."))));
        executable(&dir.path().join("plain-agent"), 0o644);
        assert!(!executable_in("plain-agent", Some(absolute)));
    }
    #[test]
    fn detection_reports_configs_and_recipes_without_paths() {
        let home = tempfile::tempdir().expect("home");
        fs::create_dir_all(home.path().join(".claude")).expect("config");
        let value = detection_from(None, Some(home.path()));
        assert_eq!(value["agents"][0]["config"], true);
        assert_eq!(value["agents"][0]["executable"], false);
        let text = value.to_string();
        assert!(text.contains("puffkip agent -- claude"));
        assert!(text.contains("puffkip herdr run -- claude"));
        assert!(text.contains("puffkip shims path"));
        assert!(!text.contains(home.path().to_str().unwrap()));
        let mut lines = Vec::new();
        render(&value, &mut lines);
        let lines = lines.join("\n");
        assert!(lines.contains("puffkip agent -- claude"));
        assert!(lines.contains("MCP is independent"));
    }
    #[test]
    fn detection_includes_launchers_and_catalog_order() {
        let dir = tempfile::tempdir().expect("dir");
        executable(&dir.path().join("hc"), 0o755);
        executable(&dir.path().join("orca"), 0o755);
        let value = detection_from(Some(dir.path().as_os_str()), None);
        assert_eq!(value["launchers"]["herdr"]["executable"], true);
        assert_eq!(value["launchers"]["orca"]["executable"], true);
        let names: Vec<&str> = value["agents"]
            .as_array()
            .expect("agents")
            .iter()
            .map(|a| a["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, origin::AGENTS);
    }
    #[test]
    fn shell_requires_global_scope() {
        assert!(validate(&args("manual", Some("bash"))).is_err());
        assert!(validate(&args("global", Some("bash"))).is_ok());
        assert!(validate(&args("project", None)).is_ok());
    }
}
