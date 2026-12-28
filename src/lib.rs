pub mod adapters;
pub mod adaptive;
mod aliases;
pub mod brand;
pub mod calibration;
mod changes;
pub mod client;
mod compose;
pub mod context;
mod cooldown;
mod cpu_gate;
pub mod daemon;
pub mod dashboard;
pub mod database;
pub mod distribution;
mod docker_vm;
mod duplicates;
mod guard;
pub mod herdr;
pub mod hooks;
pub mod identity;
pub mod integration;
pub mod integrations;
pub mod ipc;
mod javascript;
mod latest;
mod launchers;
pub mod learning;
pub mod legacy;
mod mascot;
pub mod mcp;
mod menu;
mod metrics;
pub mod observation;
pub mod onboard;
pub mod origin;
mod origin_git;
mod ownership;
pub mod platform;
pub mod policy;
pub mod prevention;
mod project;
pub mod protocol;
mod registry;
pub mod reports;
mod rotation;
pub mod runner;
pub mod runtime;
pub mod schedule;
pub mod scope;
pub mod service;
pub mod settings;
mod settings_ui;
pub mod setup;
mod shell;
pub mod shims;
pub mod simulation;
mod store;
mod usage;
mod wrappers;

mod groups_ui;
pub mod views;

pub mod performance;
mod timeline;
pub mod trend;
mod utility;
pub use timeline::show as show_timeline;

mod checkout_names;

pub mod agents;
mod coverage;
mod external;

pub fn show_external(hours: u64, json: bool) -> std::io::Result<i32> {
    let value = external::report(&database::reader()?, hours);
    if json {
        println!("{value}");
    } else {
        if value["available"] == true {
            println!(
                "External builds · last {hours} h · {} confirmed",
                value["count"]
            );
            for row in value["latest"].as_array().into_iter().flatten() {
                let rss = row["rss_bytes"]
                    .as_u64()
                    .map(|n| format!("{} MiB", n >> 20))
                    .unwrap_or_else(|| "unknown".into());
                println!(
                    "  {} · {} · RSS {rss}",
                    row["agent"].as_str().unwrap_or("unknown"),
                    row["profile"].as_str().unwrap_or("unknown")
                );
            }
        }
        if let Some(rows) = value["coverage"].as_array().filter(|v| !v.is_empty()) {
            println!("Observed coverage · small Vitest excluded from percentage");
            for row in rows {
                let number = |key: &str| {
                    row[key]
                        .as_u64()
                        .map_or_else(|| "-".to_string(), |n| n.to_string())
                };
                let percent = row["observed_percent"]
                    .as_u64()
                    .map_or_else(|| "-".to_string(), |n| format!("{n}%"));
                println!(
                    "  {} · {} · {} started · {} external · {} small · {percent}",
                    row["agent"].as_str().unwrap_or("unknown"),
                    row["tool"].as_str().unwrap_or("unknown"),
                    number("started"),
                    number("external"),
                    number("small")
                );
            }
        }
        for tip in value["recommendations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str())
        {
            println!("{tip}");
        }
    }
    Ok(0)
}

mod dependencies;
mod elastic;
pub mod forecast;
