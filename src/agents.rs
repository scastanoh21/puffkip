//! Local agent and launcher detection, coverage check and setup preview.
//!
//! Detection inspects only absolute `PATH` directories for executable files,
//! whether known client config paths exist and whether managed shim links are
//! present. It never executes a tool, reads config contents or exposes local
//! paths.
use crate::origin;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Prepend the verified managed shim directory after a successful lookup.
const PATH_RECIPE: &str = "_puffkip_shims=$(puffkip shims path) && [ -n \"$_puffkip_shims\" ] && export PATH=\"$_puffkip_shims${PATH:+:$PATH}\"";
/// Explicit fallback for commands that bypass shims, such as absolute paths.
const RUN_RECIPE: &str = "puffkip run -- COMMAND";
const SETUP_RECIPE: &str = "puffkip shims enable standard --yes";
const IDE_RECIPE: &str = "puffkip launcher AGENT";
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
fn has_usable_home(home: Option<&Path>) -> Option<&Path> {
    home.filter(|path| path.is_absolute() && *path != Path::new("/"))
}

fn shim_directory_in(home: Option<&Path>) -> Option<PathBuf> {
    let home = has_usable_home(home)?;
    Some(
        home.join(".local")
            .join("share")
            .join(crate::brand::SLUG)
            .join("shims"),
    )
}

fn shims_verified_in(home: Option<&Path>) -> bool {
    let Some(directory) = shim_directory_in(home) else {
        return false;
    };
    let Ok(current) = env::current_exe() else {
        return false;
    };
    current.is_absolute() && crate::herdr::validate_shims(&directory, &current).is_ok()
}

fn shims_path_first_in(path_env: Option<&OsStr>, home: Option<&Path>) -> bool {
    let Some(directory) = shim_directory_in(home) else {
        return false;
    };
    let Some(path) = path_env else {
        return false;
    };
    env::split_paths(path)
        .next()
        .is_some_and(|first| first == directory)
}

fn detection_from(path_env: Option<&OsStr>, home: Option<&Path>) -> Value {
    let shims_verified = shims_verified_in(home);
    let path_first = shims_verified && shims_path_first_in(path_env, home);
    let stale_path = shims_verified && !path_first;
    let stale_recipe = if stale_path {
        Value::String(PATH_RECIPE.to_owned())
    } else {
        Value::Null
    };
    let setup_recipe = if shims_verified {
        Value::Null
    } else {
        Value::String(SETUP_RECIPE.to_owned())
    };
    let recipes = |name: &str| {
        let launcher = format!("puffkip launcher {name}");
        json!({
            "agent": format!("puffkip agent -- {name}"),
            "herdr": format!("puffkip herdr run -- {name}"),
            "orca": format!("puffkip agent -- {name}"),
            "orca_path": PATH_RECIPE,
            "path": PATH_RECIPE,
            "launcher": launcher,
            "ide": format!("puffkip launcher {name}"),
            "verify": format!("puffkip herdr check -- {name}"),
            "fallback": RUN_RECIPE,
            "run": RUN_RECIPE,
            "stale_path": stale_recipe.clone(),
        })
    };
    let agents: Vec<Value> = origin::CATALOG
        .iter()
        .map(|agent| {
            json!({
                "name": agent.name, "label": agent.label,
                "executable": executable_in(agent.name, path_env),
                "config": config_present_in(agent.name, home),
                "recipes": recipes(agent.name),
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
        "guidance": {
            "shims_installed": shims_verified,
            "shims_verified": shims_verified,
            "path_first": path_first,
            "stale_path": stale_path,
            "path": PATH_RECIPE,
            "stale_path_recipe": stale_recipe.clone(),
            "setup": setup_recipe,
            "ide": IDE_RECIPE,
            "verify": "puffkip herdr check -- AGENT",
            "fallback": RUN_RECIPE,
        },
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
        for (kind, key) in [
            ("direct", "agent"),
            ("orca", "orca"),
            ("herdr", "herdr"),
            ("ide", "launcher"),
        ] {
            out.push(format!(
                "    {kind:<6}  {}",
                agent["recipes"][key].as_str().unwrap_or("")
            ));
        }
    }
    out.push("Launchers".to_string());
    for (kind, tool) in [("herdr", "hc"), ("orca", "orca")] {
        let hit = yes(&value["launchers"][kind]["executable"]);
        out.push(format!("  {kind} ({tool}) executable={hit}"));
    }
    let guidance = &value["guidance"];
    out.push("Verified shims".to_string());
    if guidance["shims_verified"].as_bool() == Some(true) {
        if guidance["stale_path"].as_bool() == Some(true) {
            out.push(format!(
                "  stale PATH · current session  {}",
                guidance["stale_path_recipe"]
                    .as_str()
                    .unwrap_or(PATH_RECIPE)
            ));
        } else {
            out.push("  PATH puts verified shims first".to_string());
        }
    } else {
        out.push(format!(
            "  setup  {}",
            guidance["setup"].as_str().unwrap_or(SETUP_RECIPE)
        ));
    }
    out.push(format!(
        "  Orca launcher PATH  {}",
        guidance["path"].as_str().unwrap_or(PATH_RECIPE)
    ));
    out.push(format!(
        "  IDE executable      {}",
        guidance["ide"].as_str().unwrap_or(IDE_RECIPE)
    ));
    out.push(format!(
        "  verify child PATH   {}",
        guidance["verify"]
            .as_str()
            .unwrap_or("puffkip herdr check -- AGENT")
    ));
    out.push(format!(
        "  explicit fallback   {}",
        guidance["fallback"].as_str().unwrap_or(RUN_RECIPE)
    ));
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
    fn detection_recipes_are_copyable_for_direct_orca_herdr_and_ide() {
        assert!(PATH_RECIPE.starts_with("_puffkip_shims=$(puffkip shims path) &&"));
        assert!(PATH_RECIPE.contains("&& [ -n \"$_puffkip_shims\" ] && export PATH="));
        assert!(!PATH_RECIPE.contains("export PATH=\"$(puffkip shims path)"));
        let value = detection_from(None, None);
        assert_eq!(value["guidance"]["shims_installed"].as_bool(), Some(false));
        assert_eq!(value["guidance"]["shims_verified"].as_bool(), Some(false));
        assert_eq!(value["guidance"]["stale_path"].as_bool(), Some(false));
        assert!(value["guidance"]["stale_path_recipe"].is_null());
        assert_eq!(value["guidance"]["path"].as_str(), Some(PATH_RECIPE));
        assert_eq!(value["guidance"]["ide"].as_str(), Some(IDE_RECIPE));
        assert_eq!(value["guidance"]["fallback"].as_str(), Some(RUN_RECIPE));
        for agent in value["agents"].as_array().expect("agents") {
            let name = agent["name"].as_str().expect("name");
            let recipes = &agent["recipes"];
            let direct = format!("puffkip agent -- {name}");
            let herdr = format!("puffkip herdr run -- {name}");
            let ide = format!("puffkip launcher {name}");
            let verify = format!("puffkip herdr check -- {name}");
            assert_eq!(recipes["agent"].as_str(), Some(direct.as_str()));
            assert_eq!(recipes["orca"].as_str(), Some(direct.as_str()));
            assert_eq!(recipes["herdr"].as_str(), Some(herdr.as_str()));
            assert_eq!(recipes["orca_path"].as_str(), Some(PATH_RECIPE));
            assert_eq!(recipes["path"].as_str(), Some(PATH_RECIPE));
            assert_eq!(recipes["launcher"].as_str(), Some(ide.as_str()));
            assert_eq!(recipes["ide"].as_str(), Some(ide.as_str()));
            assert_eq!(recipes["verify"].as_str(), Some(verify.as_str()));
            assert_eq!(recipes["fallback"].as_str(), Some(RUN_RECIPE));
            assert_eq!(recipes["run"].as_str(), Some(RUN_RECIPE));
            assert!(recipes["stale_path"].is_null());
            assert_eq!(agent["mcp"].as_str(), Some("independent"));
        }
        let text = value.to_string();
        for needle in [
            "puffkip agent -- claude",
            "puffkip herdr run -- claude",
            "puffkip launcher claude",
            "puffkip herdr check -- claude",
            "puffkip shims path",
            "$(puffkip shims path) &&",
            "&& export PATH=",
            "puffkip run -- COMMAND",
        ] {
            assert!(text.contains(needle), "missing {needle} in {text}");
        }
        let mut lines = Vec::new();
        render(&value, &mut lines);
        let rendered = lines.join("\n");
        for needle in [
            "puffkip agent -- claude",
            "puffkip herdr run -- claude",
            "puffkip launcher claude",
            PATH_RECIPE,
            SETUP_RECIPE,
            IDE_RECIPE,
            RUN_RECIPE,
        ] {
            assert!(rendered.contains(needle), "missing {needle} in {rendered}");
        }
        assert!(!rendered.contains("stale PATH ·"));
    }
    #[test]
    fn stale_path_guidance_requires_verified_shims_and_path_priority() {
        let dir = tempfile::tempdir().expect("dir");
        let home = dir.path().join("private-home");
        let shims = home.join(".local/share/puffkip/shims");
        let stale_bin = dir.path().join("private-bin");
        fs::create_dir_all(&shims).expect("shims");
        fs::create_dir_all(&stale_bin).expect("bin");
        let stale_path =
            env::join_paths([stale_bin.as_os_str(), OsStr::new("/usr/bin")]).expect("PATH");
        let before = detection_from(Some(stale_path.as_os_str()), Some(&home));
        assert_eq!(before["guidance"]["shims_installed"].as_bool(), Some(false));
        assert_eq!(before["guidance"]["stale_path"].as_bool(), Some(false));
        assert!(before["guidance"]["stale_path_recipe"].is_null());
        let mut lines = Vec::new();
        render(&before, &mut lines);
        let rendered = lines.join("\n");
        assert!(rendered.contains(SETUP_RECIPE));
        assert!(!rendered.contains("stale PATH ·"));

        let current = env::current_exe().expect("current exe");
        assert!(current.is_absolute());
        let link_shims = |target: &Path| {
            for tool in crate::shims::STANDARD {
                let link = shims.join(tool);
                let _ = fs::remove_file(&link);
                std::os::unix::fs::symlink(target, &link).expect("shim link");
            }
        };
        std::os::unix::fs::symlink(&current, shims.join("cargo")).expect("partial shim link");
        let partial = detection_from(Some(stale_path.as_os_str()), Some(&home));
        assert_eq!(
            partial["guidance"]["shims_installed"].as_bool(),
            Some(false)
        );
        assert_eq!(partial["guidance"]["stale_path"].as_bool(), Some(false));

        let foreign = dir.path().join("puffkip");
        executable(&foreign, 0o755);
        link_shims(&foreign);
        let wrong = detection_from(Some(stale_path.as_os_str()), Some(&home));
        assert_eq!(wrong["guidance"]["shims_installed"].as_bool(), Some(false));
        assert_eq!(wrong["guidance"]["stale_path"].as_bool(), Some(false));

        link_shims(&current);
        let stale = detection_from(Some(stale_path.as_os_str()), Some(&home));
        assert_eq!(stale["guidance"]["shims_installed"].as_bool(), Some(true));
        assert_eq!(stale["guidance"]["shims_verified"].as_bool(), Some(true));
        assert_eq!(stale["guidance"]["path_first"].as_bool(), Some(false));
        assert_eq!(stale["guidance"]["stale_path"].as_bool(), Some(true));
        assert_eq!(
            stale["guidance"]["stale_path_recipe"].as_str(),
            Some(PATH_RECIPE)
        );
        assert_eq!(
            stale["agents"][0]["recipes"]["stale_path"].as_str(),
            Some(PATH_RECIPE)
        );
        let text = stale.to_string();
        let home_text = home.to_str().expect("home");
        let stale_text = stale_bin.to_str().expect("stale bin");
        assert!(!text.contains(home_text) && !text.contains(stale_text));
        assert!(!text.contains("enable standard"));
        let mut lines = Vec::new();
        render(&stale, &mut lines);
        let rendered = lines.join("\n");
        assert!(rendered.contains("stale PATH · current session"));
        assert!(rendered.contains(PATH_RECIPE));
        assert!(!rendered.contains("enable standard"));
        assert!(!rendered.contains("--shell"));
        assert!(!rendered.contains(home_text) && !rendered.contains(stale_text));

        let managed_first =
            env::join_paths([shims.as_os_str(), stale_bin.as_os_str()]).expect("PATH");
        let active = detection_from(Some(managed_first.as_os_str()), Some(&home));
        assert_eq!(active["guidance"]["path_first"].as_bool(), Some(true));
        assert_eq!(active["guidance"]["stale_path"].as_bool(), Some(false));
        assert!(active["guidance"]["stale_path_recipe"].is_null());
        assert!(active["agents"][0]["recipes"]["stale_path"].is_null());
        let mut lines = Vec::new();
        render(&active, &mut lines);
        let rendered = lines.join("\n");
        assert!(rendered.contains("PATH puts verified shims first"));
        assert!(!rendered.contains("stale PATH ·"));

        let managed_later =
            env::join_paths([stale_bin.as_os_str(), shims.as_os_str()]).expect("PATH");
        let lagging = detection_from(Some(managed_later.as_os_str()), Some(&home));
        assert_eq!(lagging["guidance"]["path_first"].as_bool(), Some(false));
        assert_eq!(lagging["guidance"]["stale_path"].as_bool(), Some(true));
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
